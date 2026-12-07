//! Telemetry: an OTLP receiver that stands in for the APM in staging (T1 traces, T2 logs, T3
//! exporter settings, T4 metrics). It joins the app's spans to the trips that reached Stuntman, so
//! a trace shows where the app waited on a provider.

pub mod config;
pub mod metrics;
pub mod query;
pub mod receiver;
pub mod store;
pub mod tools;
pub mod udp;

use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
};

use axum::{extract::State, http::header, response::IntoResponse, routing::get, Router};
use stuntman_core::{store::Db, Ctx, Module, Tool};

static DBS: OnceLock<Mutex<HashMap<String, Db>>> = OnceLock::new();
static PORTS: OnceLock<(u16, u16)> = OnceLock::new();

/// A panic elsewhere must not poison the map for every environment: the map stays valid.
fn dbs() -> std::sync::MutexGuard<'static, HashMap<String, Db>> {
    DBS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// Telemetry's own SQLite file per environment: high write volume never waits behind the other
/// services. Opens outside the lock: an environment deleted mid-request fails only that request.
pub fn db(ctx: &Ctx) -> Db {
    if let Some(db) = dbs().get(&*ctx.env) {
        return db.clone();
    }
    let db = Db::open(&ctx.path("telemetry.sqlite")).expect("telemetry.sqlite");
    db.migrate(store::SQL).expect("telemetry migrations");
    dbs().entry(ctx.env.to_string()).or_insert(db).clone()
}

/// (OTLP/HTTP, OTLP/gRPC) defaults for a new settings file.
pub fn ports() -> (u16, u16) {
    *PORTS.get().unwrap_or(&(4318, 4317))
}

pub struct Telemetry {
    pub http_port: u16,
    pub grpc_port: u16,
    pub gelf_port: u16,
    pub statsd_port: u16,
}

impl Module for Telemetry {
    fn id(&self) -> &'static str {
        "telemetry"
    }

    fn migrations(&self) -> &'static str {
        ""
    }

    fn tools(&self) -> Vec<Tool> {
        tools::all()
    }

    fn extra_routes(&self) -> Router<Ctx> {
        Router::new().route("/gelf", axum::routing::post(|State(ctx): State<Ctx>, body: axum::body::Bytes| async move {
            match udp::gelf_in(&ctx, &body).await { Ok(_) => axum::http::StatusCode::ACCEPTED.into_response(), Err(e) => (axum::http::StatusCode::BAD_REQUEST, e).into_response() }
        })).route("/api/telemetry/settings.yaml", get(|State(ctx): State<Ctx>| async move {
            ([(header::CONTENT_TYPE, "application/yaml")], std::fs::read_to_string(config::file(&ctx)).unwrap_or_default()).into_response()
        }))
    }

    fn start(&self, ctx: Ctx) {
        let _ = PORTS.set((self.http_port, self.grpc_port));
        db(&ctx);
        if let Err(e) = config::get(&ctx) {
            eprintln!("telemetry settings: {}", e.message);
        }
        tokio::spawn(async move {
            while !ctx.state.gone() {
                if let Ok(s) = config::get(&ctx) {
                    let _ = store::sweep(&ctx, &s).await;
                }
                tokio::time::sleep(std::time::Duration::from_secs(15)).await;
            }
        });
    }

    /// The OTLP ports are shared: the default environment's settings own them (and "refused"
    /// there takes them down); each batch goes to the environment of its host or /e/<name> prefix.
    fn listen(&self, envs: stuntman_core::env::Envs) {
        let _ = PORTS.set((self.http_port, self.grpc_port));
        udp::serve(envs.clone(), self.gelf_port, self.statsd_port);
        tokio::spawn(async move {
            loop {
                // Also picks up provoke expiry and edits made to the YAML file by hand.
                receiver::reconcile(&envs).await;
                tokio::time::sleep(std::time::Duration::from_secs(15)).await;
            }
        });
    }

    fn stop(&self, ctx: &Ctx) {
        dbs().remove(&*ctx.env);
    }
}

#[cfg(test)]
mod t {
    use std::sync::Arc;

    use stuntman_core::{callback::Signer, env::{EnvFile, EnvState, Envs}, live::Live};

    use super::*;

    fn ctx(env: &str, dir: std::path::PathBuf) -> Ctx {
        let keys = std::env::temp_dir().join(format!("telemetry-test-keys-{}", std::process::id()));
        std::fs::create_dir_all(&keys).unwrap();
        Ctx { env: env.into(), state: Arc::new(EnvState::new(EnvFile::new(env))), envs: Envs::default(), db: Db::memory(), live: Live::default(), data_dir: Arc::new(dir),
            http: reqwest::Client::new(), signer: Arc::new(Signer::load_or_create(&keys.join("k.pem")).unwrap()), host: "localhost".into() }
    }

    /// 05/12: an environment deleted while its telemetry.sqlite was opening poisoned the map, and
    /// every later request to every environment panicked (502 behind the proxy) until a restart.
    #[test]
    fn deleted_environment_does_not_take_the_others_down() {
        let gone = ctx("gone", std::env::temp_dir().join(format!("telemetry-test-gone-{}/nope", std::process::id())));
        assert!(std::thread::spawn(move || { db(&gone); }).join().is_err(), "no folder, no database");

        let dir = std::env::temp_dir().join(format!("telemetry-test-ok-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ok = ctx("ok", dir);
        db(&ok);
        Telemetry { http_port: 0, grpc_port: 0, gelf_port: 0, statsd_port: 0 }.stop(&ok);
    }
}
