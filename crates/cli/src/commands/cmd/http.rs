//! Isolate each workflow HTTP client from registry credentials and trust policy.
use std::time::Duration;

use rscue_core::{MaterializedList, MaterializedStruct, ValueKind};
use rscue_stdlib::go_time::parse_go_duration;
use ureq::tls::{PemItem, RootCerts, TlsConfig, parse_pem};

use super::{Input, Updates, Value, bytes, fields, string, strings};

fn msg(error: impl ToString) -> String {
    error.to_string()
}

fn tls(input: Input<'_>) -> Result<TlsConfig, String> {
    let verify = input.boolean("verify", true)?;
    let roots = if let Some(cert) = input.optional("caCert")?
        && verify
    {
        let mut certs = vec![];
        for item in parse_pem(bytes(cert)?) {
            if let PemItem::Certificate(cert) = item.map_err(msg)? {
                certs.push(cert);
            }
        }
        if certs.is_empty() {
            return Err("invalid caCert: no certificates".into());
        }
        RootCerts::new_with_certs(&certs)
    } else {
        RootCerts::PlatformVerifier
    };
    Ok(TlsConfig::builder()
        .root_certs(roots)
        .disable_verification(!verify)
        .build())
}

pub(super) fn request(input: Input<'_>) -> Result<Updates, String> {
    let method = input.text("method")?;
    let url = input.text("url")?;
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(format!(
            "unsupported protocol scheme {:?}",
            url.split(':').next().unwrap_or("")
        ));
    }
    let timeout = match input.optional("timeout")? {
        Some(v) => {
            let ns = parse_go_duration(string(v)?).map_err(msg)?;
            if ns <= 0 {
                return Err("timeout must be positive".into());
            }
            Some(Duration::from_nanos(ns as u64))
        }
        None => None,
    };
    let mut config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .tls_config(tls(Input(input.get("tls")?))?)
        .timeout_global(timeout);
    if !input.boolean("followRedirects", true)? {
        config = config.max_redirects(0).max_redirects_will_error(false);
    }
    let agent = config.build().new_agent();
    let mut builder = ureq::http::Request::builder().uri(url).method(method);
    let req = Input(input.get("request")?);
    for (name, value) in fields(req.get("header")?) {
        if value.kind() == ValueKind::List {
            for text in strings(value)? {
                builder = builder.header(&name, text);
            }
        } else {
            builder = builder.header(&name, string(value)?);
        }
    }
    if fields(req.get("trailer")?).next().is_some() {
        return Err("HTTP request trailers are not supported".into());
    }
    let body = req.optional("body")?.map(bytes).transpose()?;
    let mut response = if let Some(body) = body {
        agent.run(builder.body(body).map_err(msg)?)
    } else {
        agent.run(builder.body(()).map_err(msg)?)
    }
    .map_err(msg)?;
    let mut headers = MaterializedStruct::new();
    for name in response.headers().keys() {
        let key = name
            .as_str()
            .split('-')
            .map(|part| {
                let mut part = part.to_owned();
                if let Some(first) = part.get_mut(..1) {
                    first.make_ascii_uppercase();
                }
                part
            })
            .collect::<Vec<_>>()
            .join("-");
        let values = response
            .headers()
            .get_all(name)
            .iter()
            .map(|v| Value::string(String::from_utf8_lossy(v.as_bytes())))
            .collect();
        headers = headers.with_field(key, Value::List(MaterializedList::closed(values)));
    }
    let status = response.status();
    let body = response
        .body_mut()
        .with_config()
        .limit(256 * 1024 * 1024)
        .read_to_vec()
        .map_err(msg)?;
    let value = MaterializedStruct::new()
        .with_field("status", Value::string(status.to_string()))
        .with_field("statusCode", Value::int(i64::from(status.as_u16())))
        .with_field("header", Value::Struct(headers))
        .with_field("body", Input(input.get("response")?).blob("body", body)?);
    Ok(vec![("response".into(), Value::Struct(value))])
}
