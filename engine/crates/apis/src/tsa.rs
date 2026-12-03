//! RFC 3161 time-stamp authority, for a plugin whose route says `native: tsa.stamp` (the Soluti ACT).
//! A TimeStampReq (DER) in, a TimeStampResp (DER, base64 in {{ result.der }}) out. The token is a CMS
//! SignedData over TSTInfo, signed by the plugin's own RSA key (data/keys/plugins/<name>.key.pem) with
//! a certificate from the Stuntman Test CA (critical EKU id-kp-timeStamping). The imprint, nonce and
//! policy go back as sent. A malformed request gets a PKIStatus rejection, as a real TSA answers.

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use rsa::{pkcs8::EncodePrivateKey, Pkcs1v15Sign};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::{ca, pades::{self, oid, seq, tlv}, people, plugin::Plugin, restpki::Native};

const SHA256: &str = "2.16.840.1.101.3.4.2.1";
const TST_INFO: &str = "1.2.840.113549.1.9.16.1.4";
/// Answered when the request names no policy. A test arc, never an ICP-Brasil one.
const POLICY: &str = "2.16.76.1.6.99";

/// One DER element at the start of `b`: (tag, the whole element, its content).
fn el(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = b.split_first()?;
    let (&l0, rest) = rest.split_first()?;
    let (len, head) = if l0 < 0x80 {
        (l0 as usize, 2)
    } else {
        let n = (l0 & 0x7f) as usize;
        if n == 0 || n > 4 || rest.len() < n {
            return None;
        }
        (rest[..n].iter().fold(0usize, |a, x| a << 8 | *x as usize), 2 + n)
    };
    let end = head.checked_add(len)?;
    (b.len() >= end).then(|| (tag, &b[..end], &b[head..end]))
}

fn items(mut c: &[u8]) -> Option<Vec<(u8, &[u8], &[u8])>> {
    let mut v = vec![];
    while !c.is_empty() {
        let e = el(c)?;
        c = &c[e.1.len()..];
        v.push(e);
    }
    Some(v)
}

struct Req<'a> {
    /// The messageImprint element, as sent.
    imprint: &'a [u8],
    hash: &'a [u8],
    hash_oid: String,
    policy: Option<&'a [u8]>,
    nonce: Option<&'a [u8]>,
    cert_req: bool,
}

/// Hash algorithms a TSA takes and their digest sizes.
fn digest_len(o: &str) -> Option<usize> {
    match o {
        "1.3.14.3.2.26" => Some(20),
        SHA256 => Some(32),
        "2.16.840.1.101.3.4.2.2" => Some(48),
        "2.16.840.1.101.3.4.2.3" => Some(64),
        _ => None,
    }
}

fn oid_text(c: &[u8]) -> String {
    let mut out = vec![];
    let mut x: u64 = 0;
    for (i, b) in c.iter().enumerate() {
        x = x << 7 | (b & 0x7f) as u64;
        if b & 0x80 == 0 {
            if out.is_empty() {
                let first = if i == 0 { x.min(80) / 40 } else { 2 };
                out.push(first.min(2));
                out.push(x - out[0] * 40);
            } else {
                out.push(x);
            }
            x = 0;
        }
    }
    out.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(".")
}

/// TimeStampReq ::= SEQUENCE { version, messageImprint, reqPolicy?, nonce?, certReq?, [0] extensions? }
fn parse(b: &[u8]) -> Result<Req<'_>, &'static str> {
    let (tag, whole, c) = el(b).ok_or("not DER")?;
    if tag != 0x30 || whole.len() != b.len() {
        return Err("not a TimeStampReq");
    }
    let it = items(c).ok_or("not DER")?;
    let (Some(v), Some(mi)) = (it.first(), it.get(1)) else { return Err("not a TimeStampReq") };
    if v.0 != 0x02 || v.2 != [1] || mi.0 != 0x30 {
        return Err("not a v1 TimeStampReq");
    }
    let m = items(mi.2).ok_or("not DER")?;
    let alg = m.first().and_then(|a| items(a.2)).and_then(|a| a.first().filter(|o| o.0 == 0x06).map(|o| oid_text(o.2))).ok_or("no hash algorithm")?;
    let hash = m.get(1).filter(|h| h.0 == 0x04).map(|h| h.2).ok_or("no hash")?;
    let mut r = Req { imprint: mi.1, hash, hash_oid: alg, policy: None, nonce: None, cert_req: false };
    for e in &it[2..] {
        match e.0 {
            0x06 => r.policy = Some(e.1),
            0x02 => r.nonce = Some(e.1),
            0x01 => r.cert_req = e.2 != [0],
            _ => {}
        }
    }
    Ok(r)
}

/// TimeStampResp with PKIStatus rejection (2) and a failInfo bit (0 badAlg, 2 badRequest, 5 badDataFormat).
fn rejection(bit: u8) -> Vec<u8> {
    let unused = 7 - bit % 8;
    seq(&[&seq(&[&tlv(0x02, &[2]), &tlv(0x03, &[unused, 0x80 >> bit])])])
}

/// "20261203141516Z", the time now (UTC).
fn gen_time() -> String {
    let t = time::OffsetDateTime::now_utc();
    format!("{:04}{:02}{:02}{:02}{:02}{:02}Z", t.year(), t.month() as u8, t.day(), t.hour(), t.minute(), t.second())
}

/// The TSA certificate, issued once per plugin key and kept next to it.
fn tsa_cert(name: &str, key: &rsa::RsaPrivateKey) -> Result<Vec<u8>, String> {
    let path = ca::keys_dir().join("plugins").join(format!("{name}.tsa.der"));
    if let Ok(der) = std::fs::read(&path) {
        return Ok(der);
    }
    let der = ca::get().tsa(&format!("Stuntman ACT {name}"), key.to_pkcs8_der().map_err(|e| e.to_string())?.as_bytes())?;
    let _ = std::fs::write(&path, &der);
    Ok(der)
}

fn rejected(reason: &str, bit: u8) -> Native {
    Native { answer: "rejected", result: json!({"der": B64.encode(rejection(bit))}), note: json!({"reason": reason}) }
}

pub fn stamp(p: &Plugin, body: &[u8]) -> Native {
    let r = match parse(body) {
        Ok(r) => r,
        Err(e) => return rejected(e, 5),
    };
    if digest_len(&r.hash_oid) != Some(r.hash.len()) {
        return rejected(&format!("hash {} with {} bytes", r.hash_oid, r.hash.len()), 0);
    }
    match token(p, &r) {
        Ok((der, note)) => Native { answer: "stamped", result: json!({"der": B64.encode(der)}), note },
        Err(e) => rejected(&e, 2),
    }
}

fn token(p: &Plugin, r: &Req) -> Result<(Vec<u8>, serde_json::Value), String> {
    let name = &p.service.name;
    let key = people::plugin_key(name)?;
    let cert = tsa_cert(name, &key)?;
    let mut serial = rand::random::<[u8; 8]>().to_vec();
    serial[0] &= 0x7f;
    let when = gen_time();
    let policy = r.policy.map(<[u8]>::to_vec).unwrap_or_else(|| oid(POLICY));
    let tst = seq(&[&tlv(0x02, &[1]), &policy, r.imprint, &tlv(0x02, &serial), &tlv(0x18, when.as_bytes()), r.nonce.unwrap_or_default()]);

    let attrs = pades::signed_attrs_of(TST_INFO, &Sha256::digest(&tst), &cert)?;
    let sig = key.sign(Pkcs1v15Sign::new::<Sha256>(), &Sha256::digest(&attrs)).map_err(|e| e.to_string())?;
    let ci = pades::cert_info(&cert)?;
    let alg = seq(&[&oid(SHA256)]);
    let mut implicit = attrs.clone();
    implicit[0] = 0xa0;
    let signer = seq(&[&tlv(0x02, &[1]), &seq(&[&ci.issuer, &tlv(0x02, &ci.serial)]), &alg, &implicit,
        &seq(&[&oid("1.2.840.113549.1.1.1"), &[0x05, 0x00]]), &tlv(0x04, &sig)]);
    let certs = if r.cert_req { tlv(0xa0, &cert) } else { vec![] };
    let sd = seq(&[&tlv(0x02, &[3]), &tlv(0x31, &alg), &seq(&[&oid(TST_INFO), &tlv(0xa0, &tlv(0x04, &tst))]), &certs, &tlv(0x31, &signer)]);
    let resp = seq(&[&seq(&[&tlv(0x02, &[0])]), &seq(&[&oid("1.2.840.113549.1.7.2"), &tlv(0xa0, &sd)])]);
    let note = json!({"serial": hex::encode(&serial), "genTime": when, "imprint": hex::encode(r.hash), "hashAlgorithm": r.hash_oid,
        "nonce": r.nonce.and_then(el).map(|n| hex::encode(n.2)), "certReq": r.cert_req, "policy": r.policy.and_then(el).map(|o| oid_text(o.2)).unwrap_or(POLICY.into())});
    Ok((resp, note))
}

#[cfg(test)]
mod t {
    use super::*;

    fn req(hash: &[u8], nonce: Option<&[u8]>) -> Vec<u8> {
        let mi = seq(&[&seq(&[&oid(SHA256), &[0x05, 0x00]]), &tlv(0x04, hash)]);
        let n = nonce.map(|n| tlv(0x02, n)).unwrap_or_default();
        seq(&[&tlv(0x02, &[1]), &mi, &n, &tlv(0x01, &[0xff])])
    }

    #[test]
    fn parses_a_request_and_rejects_garbage() {
        let b = req(&[7; 32], Some(&[0x12, 0x34]));
        let r = parse(&b).unwrap();
        assert_eq!(r.hash_oid, SHA256);
        assert_eq!(r.hash, &[7; 32]);
        assert_eq!(r.nonce.unwrap(), &[0x02, 0x02, 0x12, 0x34]);
        assert!(r.cert_req);
        assert!(parse(b"<html>").is_err());
        assert!(parse(&b[..b.len() - 1]).is_err());
        assert_eq!(oid_text(&oid(TST_INFO)[2..]), TST_INFO);
        assert_eq!(rejection(5), [0x30, 0x09, 0x30, 0x07, 0x02, 0x01, 0x02, 0x03, 0x02, 0x02, 0x04]);
    }
}
