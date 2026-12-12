//! Transport-independent in-memory OCI registry for local CUE module development.
//! Production and test transports share storage, digests and immutable tag rules.
//! This is a scratch registry. It provides neither authentication nor persistence.

use crate::registry::{MAX_MODULE_BLOB_BYTES, sha256_digest};
use bytes::Bytes;
use std::collections::HashMap;

/// An HTTP request to the module registry. Other headers are handled by the transport.
pub struct Request<'a> {
    pub method: &'a str,
    pub target: &'a str,
    pub content_range: &'a str,
    pub content_type: &'a str,
    pub body: Vec<u8>,
}

/// Local OCI Distribution v2 storage. Each registry has an independent namespace.
#[derive(Default)]
pub struct MemoryRegistry {
    /// `(repository, digest)` → blob bytes.
    pub(crate) blobs: HashMap<(String, String), Bytes>,
    uploads: HashMap<(String, String), Vec<u8>>,
    next_upload: u64,
    /// `(repository, tag or digest)` → manifest JSON.
    pub(crate) manifests: HashMap<(String, String), Manifest>,
}

#[derive(Clone)]
pub(crate) struct Manifest {
    pub(crate) media_type: String,
    pub(crate) bytes: Bytes,
}

impl MemoryRegistry {
    pub(crate) fn store_manifest(
        &mut self,
        repository: &str,
        reference: &str,
        digest: &str,
        manifest: Manifest,
    ) {
        if reference != digest {
            self.manifests.insert(
                (repository.to_owned(), reference.to_owned()),
                manifest.clone(),
            );
        }
        self.manifests
            .insert((repository.to_owned(), digest.to_owned()), manifest);
    }

    /// Maximum size for a blob, including all chunks.
    pub const MAX_BLOB_SIZE: u64 = MAX_MODULE_BLOB_BYTES;

    /// Serve a single request. The caller supplies HTTP framing and suppresses bodies on HEAD.
    pub fn handle(&mut self, request: Request<'_>) -> Response {
        let path = request.target.split('?').next().unwrap_or_default();
        let Some(endpoint) = path.strip_prefix("/v2/").and_then(Endpoint::parse) else {
            return Response::not_found();
        };
        self.dispatch(endpoint, request)
    }

    pub(crate) fn dispatch(&mut self, endpoint: Endpoint<'_>, request: Request<'_>) -> Response {
        let allowed = match endpoint {
            Endpoint::Manifest { .. } => matches!(request.method, "GET" | "HEAD" | "PUT"),
            Endpoint::Upload { .. } => matches!(request.method, "POST" | "PATCH" | "PUT"),
            _ => matches!(request.method, "GET" | "HEAD"),
        };
        if !allowed {
            return Response::new("405 Method Not Allowed", "text/plain", vec![]);
        }
        let Request {
            body,
            target,
            content_type,
            content_range,
            ..
        } = request;

        match endpoint {
            Endpoint::Ping => Response::new("200 OK", "application/json", b"{}".to_vec()),
            Endpoint::Manifest {
                repository,
                reference,
            } => {
                if request.method == "PUT" {
                    return put_manifest(self, repository, reference, content_type, body);
                }
                match self
                    .manifests
                    .get(&(repository.to_owned(), reference.to_owned()))
                {
                    Some(manifest) => {
                        let mut response =
                            Response::new("200 OK", &manifest.media_type, manifest.bytes.clone());
                        response
                            .headers
                            .push(("Docker-Content-Digest", sha256_digest(&manifest.bytes)));
                        response
                    }
                    // Like real registries, so clients can tell a missing tag from a missing route.
                    None => json_response(
                        "404 Not Found",
                        serde_json::json!({ "errors": [{ "code": "MANIFEST_UNKNOWN" }] }),
                    ),
                }
            }
            Endpoint::Blob { repository, digest } => {
                match self.blobs.get(&(repository.to_owned(), digest.to_owned())) {
                    Some(blob) => {
                        let mut response =
                            Response::new("200 OK", "application/octet-stream", blob.clone());
                        response
                            .headers
                            .push(("Docker-Content-Digest", digest.to_owned()));
                        response
                    }
                    None => Response::not_found(),
                }
            }
            Endpoint::Upload { repository, id } => {
                let query = target.split_once('?').map_or("", |(_, query)| query);
                upload(
                    self,
                    repository,
                    id,
                    request.method,
                    query,
                    body,
                    content_range,
                )
            }
            Endpoint::Tags { repository } => {
                let mut tags: Vec<&str> = self
                    .manifests
                    .keys()
                    .filter(|(repo, reference)| {
                        repo == repository && !reference.starts_with("sha256:")
                    })
                    .map(|(_, tag)| tag.as_str())
                    .collect();
                if tags.is_empty() {
                    return Response::not_found();
                }
                tags.sort_unstable();
                let body = serde_json::json!({ "name": repository, "tags": tags });
                Response::new("200 OK", "application/json", body.to_string().into_bytes())
            }
        }
    }
}

fn put_manifest(
    state: &mut MemoryRegistry,
    repository: &str,
    reference: &str,
    content_type: &str,
    body: Vec<u8>,
) -> Response {
    let digest = sha256_digest(&body);
    if reference.starts_with("sha256:") && reference != digest {
        return json_response(
            "400 Bad Request",
            serde_json::json!({ "errors": [{ "code": "DIGEST_INVALID" }] }),
        );
    }
    if let Some(previous) = state
        .manifests
        .get(&(repository.to_owned(), reference.to_owned()))
    {
        let reason = if previous.bytes != body {
            "cannot overwrite tag"
        } else if previous.media_type != content_type {
            "mismatched media type"
        } else {
            return created_response(format!("/v2/{repository}/manifests/{digest}"), digest);
        };
        return json_response(
            "403 Forbidden",
            serde_json::json!({ "errors": [{
                "code": "DENIED",
                "message": format!("requested access to the resource is denied: {reason}"),
            }] }),
        );
    }
    state.store_manifest(
        repository,
        reference,
        &digest,
        Manifest {
            media_type: content_type.to_owned(),
            bytes: body.into(),
        },
    );
    created_response(format!("/v2/{repository}/manifests/{digest}"), digest)
}

fn upload(
    state: &mut MemoryRegistry,
    repository: &str,
    id: &str,
    method: &str,
    query: &str,
    body: Vec<u8>,
    content_range: &str,
) -> Response {
    match (method, id) {
        ("POST", "") => {
            state.next_upload += 1;
            let id = state.next_upload.to_string();
            state
                .uploads
                .insert((repository.to_owned(), id.clone()), Vec::new());
            let mut response = upload_response(repository, &id, 0);
            response
                .headers
                .push(("OCI-Chunk-Min-Length", "8192".to_owned()));
            response
        }
        ("PATCH" | "PUT", _) => {
            let key = (repository.to_owned(), id.to_owned());
            let Some(bytes) = state.uploads.get_mut(&key) else {
                return Response::not_found();
            };
            if !valid_upload_range(content_range, bytes.len(), body.len()) {
                return json_response(
                    "416 Requested Range Not Satisfiable",
                    serde_json::json!({ "errors": [{ "code": "RANGE_INVALID" }] }),
                );
            }
            if bytes.len().saturating_add(body.len()) as u64 > MAX_MODULE_BLOB_BYTES {
                state.uploads.remove(&key);
                return Response::new("413 Payload Too Large", "text/plain", vec![]);
            }
            if bytes.is_empty() {
                *bytes = body;
            } else {
                bytes.extend_from_slice(&body);
            }
            if method == "PATCH" {
                return upload_response(repository, id, bytes.len());
            }
            let digest = sha256_digest(bytes);
            let bytes = state
                .uploads
                .remove(&key)
                .expect("upload was just accessed");
            if parse_form(query).get("digest") != Some(&digest) {
                return json_response(
                    "400 Bad Request",
                    serde_json::json!({ "errors": [{ "code": "DIGEST_INVALID" }] }),
                );
            }
            state
                .blobs
                .insert((repository.to_owned(), digest.clone()), bytes.into());
            created_response(format!("/v2/{repository}/blobs/{digest}"), digest)
        }
        _ => Response::not_found(),
    }
}

fn upload_response(repository: &str, id: &str, size: usize) -> Response {
    let mut response = Response::new("202 Accepted", "application/octet-stream", Vec::new());
    response
        .headers
        .push(("Location", format!("/v2/{repository}/blobs/uploads/{id}")));
    response
        .headers
        .push(("Range", format!("0-{}", size.saturating_sub(1))));
    response
}

fn valid_upload_range(range: &str, offset: usize, size: usize) -> bool {
    if range.is_empty() {
        return offset == 0 || size == 0;
    }
    let end = (offset + size).saturating_sub(1);
    range == format!("{offset}-{end}")
}

fn created_response(location: String, digest: String) -> Response {
    let mut response = Response::new("201 Created", "application/octet-stream", Vec::new());
    response.headers.push(("Location", location));
    response.headers.push(("Docker-Content-Digest", digest));
    response
}

/// Decodes an `application/x-www-form-urlencoded` body.
pub(crate) fn parse_form(body: &str) -> HashMap<String, String> {
    form_pairs(body).collect()
}

pub(crate) fn form_pairs(body: &str) -> impl Iterator<Item = (String, String)> {
    let decode = |s: &str| {
        let bytes = s.replace('+', " ").into_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            let hex = bytes
                .get(i + 1..i + 3)
                .and_then(|h| std::str::from_utf8(h).ok())
                .and_then(|h| u8::from_str_radix(h, 16).ok());
            match (bytes[i], hex) {
                (b'%', Some(byte)) => {
                    out.push(byte);
                    i += 3;
                }
                (byte, _) => {
                    out.push(byte);
                    i += 1;
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    body.split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(move |(k, v)| (decode(k), decode(v)))
}

pub(crate) fn json_response(status: &'static str, body: serde_json::Value) -> Response {
    Response::new(status, "application/json", body.to_string().into_bytes())
}

/// A response to an OCI request, including the HTTP status line and headers.
#[derive(Clone)]
pub struct Response {
    pub status: &'static str,
    pub headers: Vec<(&'static str, String)>,
    pub body: Bytes,
}

impl Response {
    pub(crate) fn new(status: &'static str, content_type: &str, body: impl Into<Bytes>) -> Self {
        Self {
            status,
            headers: vec![("Content-Type", content_type.to_owned())],
            body: body.into(),
        }
    }

    pub(crate) fn not_found() -> Self {
        Self::new(
            "404 Not Found",
            "application/json",
            br#"{"errors":[{"code":"NOT_FOUND"}]}"#.to_vec(),
        )
    }
}

/// An OCI Distribution v2 endpoint under `/v2/`, split into repository and reference.
pub(crate) enum Endpoint<'a> {
    Ping,
    Manifest {
        repository: &'a str,
        reference: &'a str,
    },
    Blob {
        repository: &'a str,
        digest: &'a str,
    },
    Upload {
        repository: &'a str,
        id: &'a str,
    },
    Tags {
        repository: &'a str,
    },
}

impl<'a> Endpoint<'a> {
    /// Parses the path after `/v2/`. References never contain `/`, so the endpoint kind is read
    /// from the end; repository names may themselves contain `manifests` or `blobs` elements.
    pub(crate) fn parse(rest: &'a str) -> Option<Self> {
        if rest.is_empty() {
            return Some(Self::Ping);
        }
        if let Some(repository) = rest.strip_suffix("/tags/list") {
            return Some(Self::Tags { repository });
        }
        let (head, reference) = rest.rsplit_once('/')?;
        if let Some(repository) = head.strip_suffix("/manifests") {
            return Some(Self::Manifest {
                repository,
                reference,
            });
        }
        if let Some(repository) = head.strip_suffix("/blobs/uploads") {
            return Some(Self::Upload {
                repository,
                id: reference,
            });
        }
        let repository = head.strip_suffix("/blobs")?;
        Some(Self::Blob {
            repository,
            digest: reference,
        })
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn repository(&self) -> &'a str {
        match self {
            Self::Ping => "",
            Self::Manifest { repository, .. }
            | Self::Blob { repository, .. }
            | Self::Upload { repository, .. }
            | Self::Tags { repository } => repository,
        }
    }
}
