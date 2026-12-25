use axum::{Json, extract::{FromRequest, Multipart, Request, State}, http::{HeaderMap, StatusCode}, response::IntoResponse};
use essi_ffmpeg::FFmpeg;
use crate::reflink::reflink_or_copy;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::Url;
use serde_json::json;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use std::{future::Future, net::{IpAddr, SocketAddr}, path::Path, process::Stdio};
use tokio::{fs::{self, File}, io::{AsyncReadExt, AsyncWriteExt}, net::lookup_host, task::spawn_blocking};
use rand::{RngExt, distr::Alphanumeric};

use crate::{AppState, db};

pub struct MultipartForm(pub Multipart);

impl<S: Send + Sync> FromRequest<S> for MultipartForm {
    type Rejection = (StatusCode, Json<serde_json::Value>);

    fn from_request(req: Request, state: &S) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        async move {
            Multipart::from_request(req, state)
                .await
                .map(MultipartForm)
                .map_err(|_| (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": "Invalid/missing multipart form data",
                        "id": null
                    }))
                ))
        }
    }
}

pub fn generate_id() -> String {
    rand::rng()
        .sample_iter(Alphanumeric)
        .take(5)
        .map(char::from)
        .collect()
}

// Returns true when an IP address is globally routable, i.e. not private,
// loopback, link-local, multicast, carrier-grade-NAT or otherwise reserved.
// Used to block Server-Side Request Forgery (SSRF) via link uploads.
//
// Implemented with explicit range checks instead of `IpAddr::is_global()`,
// which is still an unstable library feature.
fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4.octets()),
        IpAddr::V6(v6) => is_public_ipv6(v6.octets()),
    }
}

fn is_public_ipv4(o: [u8; 4]) -> bool {
    match o[0] {
        0 => false,                               // 0.0.0.0/8 "this network"
        10 => false,                              // 10.0.0.0/8 private
        127 => false,                             // 127.0.0.0/8 loopback
        169 if o[1] == 254 => false,              // 169.254.0.0/16 link-local (cloud metadata)
        172 if (16..=31).contains(&o[1]) => false, // 172.16.0.0/12 private
        192 if o[1] == 168 => false,              // 192.168.0.0/16 private
        198 if o[1] == 18 || o[1] == 19 => false, // 198.18.0.0/15 benchmarking
        100 if (64..=127).contains(&o[1]) => false, // 100.64.0.0/10 carrier-grade NAT
        224..=255 => false,                       // multicast, reserved and broadcast
        _ => true,
    }
}

fn is_public_ipv6(o: [u8; 16]) -> bool {
    // IPv4-mapped (::ffff:a.b.c.d): validate the embedded IPv4 address instead.
    if o[..10].iter().all(|byte| *byte == 0) && o[10] == 0xff && o[11] == 0xff {
        return is_public_ipv4([o[12], o[13], o[14], o[15]]);
    }

    // :: (unspecified) and ::1 (loopback)
    if o.iter().all(|byte| *byte == 0) {
        return false;
    }
    if o[..15].iter().all(|byte| *byte == 0) && o[15] == 1 {
        return false;
    }

    // ff00::/8 multicast
    if o[0] == 0xff {
        return false;
    }
    // fc00::/7 unique-local addresses
    if o[0] & 0xfe == 0xfc {
        return false;
    }
    // fe80::/10 link-local
    if o[0] == 0xfe && (o[1] & 0xc0) == 0x80 {
        return false;
    }
    // 64:ff9b::/96 NAT64 and 2002::/16 6to4 transition prefixes: they can
    // embed an arbitrary IPv4 address, so they are not treated as public.
    if o.starts_with(&[0x00, 0x64, 0xff, 0x9b, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]) {
        return false;
    }
    if o[0] == 0x20 && o[1] == 0x02 {
        return false;
    }

    true
}

/// A DNS resolver that only ever returns publicly routable addresses.
///
/// It is installed on the link-download HTTP client so that the public-IP
/// check happens at connect time, on the exact resolution result that is
/// connected to. This closes the DNS-rebinding window that would otherwise
/// exist between a separate validation lookup (in `validate_link_url`) and
/// the connector performing its own lookup when opening the connection.
///
/// Note: hyper only consults the resolver for hostnames. Literal IP addresses
/// in the URL bypass it, but those are already rejected up front by
/// `validate_link_url`, so both paths are covered.
pub struct PublicOnlyResolver {
    pub allow_private: bool,
}

impl Resolve for PublicOnlyResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let allow_private = self.allow_private;
        Box::pin(async move {
            let host = name.as_str();
            let addrs = lookup_host((host, 0u16)).await?;

            let filtered: Vec<SocketAddr> = addrs
                .into_iter()
                .filter(|addr| allow_private || is_public_ip(addr.ip()))
                .collect();

            if filtered.is_empty() {
                return Err(format!("no publicly routable address for host {host}").into());
            }

            // The connector sets the real port on these addresses afterwards,
            // so resolving with port 0 (like the default resolver) is fine.
            Ok(Box::new(filtered.into_iter()) as Addrs)
        })
    }
}

// Pre-fetch validation of a link upload URL:
//  - must use the http(s) scheme
//  - must have a host
//  - unless `allow_private` is set, the host must resolve exclusively to
//    publicly routable IP addresses, which blocks SSRF against internal
//    services and cloud metadata endpoints (e.g. 169.254.169.254)
//
// This is an early, fail-fast check. The authoritative enforcement happens at
// connect time through `PublicOnlyResolver`, so a DNS answer that changes
// between this check and the actual connection cannot smuggle an internal
// address past the server.
async fn validate_link_url(url: &str, allow_private: bool) -> Result<Url, ()> {
    let parsed = Url::parse(url).map_err(|_| ())?;

    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(());
    }

    let host = parsed.host_str().ok_or(())?;

    if allow_private {
        return Ok(parsed);
    }

    // `Url::host_str()` returns IPv6 hosts wrapped in brackets (e.g. "[::1]"),
    // which the system resolver rejects. Strip the brackets so that IPv6
    // literals resolve (and get checked) just like IPv4 ones.
    let lookup_target = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);

    // Resolve every address for the host and reject the URL if any of them is
    // not publicly routable. This is a fail-fast pre-check only: the
    // authoritative enforcement happens at connect time in `PublicOnlyResolver`
    // (installed on the HTTP client), which re-resolves and filters on the very
    // connection that is made. That closes the DNS-rebinding window that would
    // otherwise exist between this check and the connector's own lookup.
    let mut resolved_any = false;
    let addresses = lookup_host((lookup_target, 0u16)).await.map_err(|_| ())?;
    for address in addresses {
        resolved_any = true;
        if !is_public_ip(address.ip()) {
            return Err(());
        }
    }

    if !resolved_any {
        return Err(());
    }

    Ok(parsed)
}

async fn is_audio_file(path: &Path) -> bool {
    let Ok(mut file) = File::open(path).await else { return false };
    let mut buffer = [0u8; 8192];
    let Ok(read) = file.read(&mut buffer).await else { return false };

    infer::get(&buffer[..read])
        .is_some_and(|kind| kind.matcher_type() == infer::MatcherType::Audio)
}

// basically: ffmpeg -i input -c:a libopus -b:a 128k -ar 48000 output
async fn compress_audio(input: &Path, output: &Path) -> bool {
    let input = input.to_path_buf();
    let output = output.to_path_buf();

    spawn_blocking(move || {
        let command = FFmpeg::new()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .input_with_file(input).done()
            .output_as_file(output)
                .format("ogg")
                .codec_audio("libopus")
                .args([
                    "-vn", // Disables any video stream
                    "-b:a", "128k", // Sets the audio bitrate to 128kbps
                    "-ar", "48000" // Sets the audio sample rate to 48kHz
                    ])
                .done()
            .start();

        match command {
            Ok(mut command) => match command.wait() {
                Ok(status) => status.success(),
                Err(error) => {
                    eprintln!("Failed waiting for ffmpeg: {error}");
                    false
                }
            },
            Err(error) => {
                eprintln!("Failed starting ffmpeg: {error}");
                false
            }
        }
    })
    .await
    .unwrap_or(false)
}

pub async fn upload_file(State(state): State<AppState>, headers: HeaderMap, MultipartForm(mut multipart): MultipartForm) -> impl IntoResponse {
    // If TOKEN is set, check if a Bearer was sent along the request
    if let Some(token) = &state.token {
        let authorization = headers
            .get("Authorization")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "));

        match authorization {
            // Constant-time comparison to avoid leaking the token through
            // timing differences in the byte-by-byte string comparison.
            Some(supplied_token) if bool::from(supplied_token.as_bytes().ct_eq(token.as_bytes())) => {}
            _ => return (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "error": "You are not allowed to use this!",
                    "id": null
                }))
            ),
        }
    }

    if let Err(error) = fs::create_dir_all(&state.temporary_path).await {
        eprintln!("Failed to create temporary directory: {error}");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "error": "Failed uploading your file",
                "id": null
            }))
        );
    }

    let mut id = generate_id();
    loop {
        match db::file_exists(&state.connection, &id).await {
            Ok(false) => break,
            Ok(true) => id = generate_id(),
            Err(error) => {
                eprintln!("Failed to check if id existed: {error}");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({
                        "error": "Failed uploading your file",
                        "id": null
                    }))
                );
            }
        }
    }

    let temp_path = state.temporary_path.join(&id);

    let mut size: u64 = 0;
    let mut saved = false;
    let mut hasher = Sha256::new();

    let storage_left = if state.max_storage_limit == 0 {
        None
    } else {
        Some(state.max_storage_limit.saturating_sub(db::get_total_size(&state.connection).await))
    };

    // Go through every field in the multipart form
    loop {
        let mut field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(_) => return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": "Invalid or missing multipart form data",
                    "id": null
                }))
            ),
        };

        match field.name().unwrap_or("") {
            "file" => {
                let mut file = match File::create(&temp_path).await {
                    Ok(f) => f,
                    Err(error) => {
                        eprintln!("Failed to create temporary file: {error}");
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({
                                "error": "Failed uploading your file",
                                "id": null
                            }))
                        );
                    }
                };

                loop {
                    let chunk = match field.chunk().await {
                        Ok(Some(chunk)) => chunk,
                        Ok(None) => break,
                        Err(error) => {
                            eprintln!("Failed to read chunk: {error}");
                            drop(file);
                            let _ = fs::remove_file(&temp_path).await;
                            return (
                                StatusCode::BAD_REQUEST,
                                Json(json!({
                                    "error": "Failed reading uploaded file data",
                                    "id": null
                                }))
                            );
                        }
                    };

                    size += chunk.len() as u64;

                    // Make sure it doesn't exceed the maximum file size limit
                    if size > state.max_file_size {
                        drop(file);
                        let _ = fs::remove_file(&temp_path).await;
                        return (
                            StatusCode::PAYLOAD_TOO_LARGE,
                            Json(json!({
                                "error": format!("File exceeds the maximum file size limit of {} megabytes", state.max_file_size / 1024 / 1024),
                                "id": null
                            }))
                        );
                    }

                    // And that there is also enough storage left
                    if storage_left.is_some_and(|left| size > left) {
                        drop(file);
                        let _ = fs::remove_file(&temp_path).await;
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({
                                "error": "The server is completely full!",
                                "id": null
                            }))
                        );
                    }

                    hasher.update(&chunk);

                    if let Err(error) = file.write_all(&chunk).await {
                        eprintln!("Failed to write chunk: {error}");
                        drop(file);
                        let _ = fs::remove_file(&temp_path).await;
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({
                                "error": "Failed uploading your file",
                                "id": null
                            }))
                        );
                    }
                }

                saved = true;
                break;
            }
            "link" => {
                let link = match field.text().await {
                    Ok(text) => text,
                    Err(error) => {
                        eprintln!("Failed to read link field: {error}");
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({
                                "error": "Failed reading the link field",
                                "id": null
                            }))
                        );
                    }
                };

                // Validate the supplied URL before fetching it. By default this
                // blocks SSRF against private/internal addresses (lifted only via
                // ALLOW_PRIVATE_LINKS for development). Redirects are followed
                // manually so that every hop goes through the same validation.
                let mut current_url = match validate_link_url(&link, state.allow_private_links).await {
                    Ok(url) => url,
                    Err(_) => {
                        eprintln!("Rejected link upload: URL is invalid or points to a non-public address");
                        return (
                            StatusCode::BAD_GATEWAY,
                            Json(json!({
                                "error": "Failed downloading from the link supplied",
                                "id": null
                            }))
                        );
                    }
                };

                let mut redirects = 0;
                // Bound the total time spent following redirects: the client
                // timeout applies per hop, so without this a slow/malicious
                // origin could hold the handler for ~10s x (1 + redirect count).
                let link_deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
                let final_response = loop {
                    if std::time::Instant::now() >= link_deadline {
                        eprintln!("Failed link download: redirect chain took too long");
                        return (
                            StatusCode::BAD_GATEWAY,
                            Json(json!({
                                "error": "Failed downloading from the link supplied",
                                "id": null
                            }))
                        );
                    }

                    let candidate = match state.client
                        .get(current_url.clone())
                        .send()
                        .await
                    {
                        Ok(response) => response,
                        Err(error) => {
                            eprintln!("Failed link download: {error}");
                            return (
                                StatusCode::BAD_GATEWAY,
                                Json(json!({
                                    "error": "Failed downloading from the link supplied",
                                    "id": null
                                }))
                            );
                        }
                    };

                    if !candidate.status().is_redirection() {
                        break candidate;
                    }

                    redirects += 1;
                    if redirects > 10 {
                        eprintln!("Rejected link upload: too many redirects");
                        return (
                            StatusCode::BAD_GATEWAY,
                            Json(json!({
                                "error": "Failed downloading from the link supplied",
                                "id": null
                            }))
                        );
                    }

                    let location = candidate
                        .headers()
                        .get(reqwest::header::LOCATION)
                        .and_then(|value| value.to_str().ok())
                        .map(|value| value.to_string());

                    let Some(location) = location else {
                        // Redirect without a target: treat it as the final response
                        break candidate;
                    };

                    let Ok(next_url) = current_url.join(&location) else {
                        eprintln!("Rejected link upload: invalid redirect target");
                        return (
                            StatusCode::BAD_GATEWAY,
                            Json(json!({
                                "error": "Failed downloading from the link supplied",
                                "id": null
                            }))
                        );
                    };

                    match validate_link_url(next_url.as_str(), state.allow_private_links).await {
                        Ok(url) => current_url = url,
                        Err(_) => {
                            eprintln!("Rejected link upload: redirect points to a non-public address");
                            return (
                                StatusCode::BAD_GATEWAY,
                                Json(json!({
                                    "error": "Failed downloading from the link supplied",
                                    "id": null
                                }))
                            );
                        }
                    }
                };

                // Only a 2xx counts as a successful download. In particular a
                // 3xx that reaches here means a redirect without a usable
                // Location header; reject it instead of storing the redirect
                // body as the uploaded file.
                if !final_response.status().is_success() {
                    eprintln!("Failed link download: unexpected status {}", final_response.status());
                    return (
                        StatusCode::BAD_GATEWAY,
                        Json(json!({
                            "error": "Failed downloading from the link supplied",
                            "id": null
                        }))
                    );
                }

                let mut response = final_response;

                let mut file = match File::create(&temp_path).await {
                    Ok(f) => f,
                    Err(error) => {
                        eprintln!("Failed to create temporary file: {error}");
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({
                                "error": "Failed uploading your file",
                                "id": null
                            }))
                        );
                    }
                };

                loop {
                    let chunk = match response.chunk().await {
                        Ok(Some(chunk)) => chunk,
                        Ok(None) => break,
                        Err(error) => {
                            eprintln!("Failed to read chunk from link: {error}");
                            drop(file);
                            let _ = fs::remove_file(&temp_path).await;
                            return (
                                StatusCode::BAD_GATEWAY,
                                Json(json!({
                                    "error": "Failed downloading from the link supplied",
                                    "id": null
                                }))
                            );
                        }
                    };

                    size += chunk.len() as u64;

                    // Make sure it doesn't exceed the maximum file size limit
                    if size > state.max_file_size {
                        drop(file);
                        let _ = fs::remove_file(&temp_path).await;
                        return (
                            StatusCode::PAYLOAD_TOO_LARGE,
                            Json(json!({
                                "error": format!("File exceeds the maximum file size limit of {} megabytes", state.max_file_size / 1024 / 1024),
                                "id": null
                            }))
                        );
                    }

                    // And that there is also enough storage left
                    if storage_left.is_some_and(|left| size > left) {
                        drop(file);
                        let _ = fs::remove_file(&temp_path).await;
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({
                                "error": "The server is completely full!",
                                "id": null
                            }))
                        );
                    }

                    hasher.update(&chunk);

                    if let Err(error) = file.write_all(&chunk).await {
                        eprintln!("Failed to write chunk: {error}");
                        drop(file);
                        let _ = fs::remove_file(&temp_path).await;
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({
                                "error": "Failed uploading your file",
                                "id": null
                            }))
                        );
                    }
                }

                saved = true;
                break;
            }
            _ => {}
        }
    }

    if !saved {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "Please send either a file or a link",
                "id": null
            }))
        );
    }

    if size == 0 {
        let _ = fs::remove_file(&temp_path).await;
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "Empty files are not allowed",
                "id": null
            }))
        );
    }

    let hash = hex::encode(hasher.finalize());

    // Make sure there is enough storage left
    if state.max_storage_limit > 0 {
        let current_total = db::get_total_size(&state.connection).await;
        if current_total.saturating_add(size) > state.max_storage_limit {
            let _ = fs::remove_file(&temp_path).await;
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "error": "The server is completely full!",
                    "id": null
                }))
            );
        }
    }

    // If the file already exists no need to recreate it
    match db::hash_exists(&state.connection, &hash).await {
        Ok(Some(existing_id)) => {
            let _ = fs::remove_file(&temp_path).await;
            return (
                StatusCode::OK,
                Json(json!({
                    "error": null,
                    "id": existing_id
                }))
            );
        }
        Ok(None) => {}
        Err(error) => {
            eprintln!("Failed to check for existing hash: {error}");
            let _ = fs::remove_file(&temp_path).await;
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "error": "Failed uploading your file",
                    "id": null
                }))
            );
        }
    }

    // If audio compression is enabled and the file is an audio file, compress it
    if state.compress_audio && is_audio_file(&temp_path).await {
        let compressed_path = state.temporary_path.join(format!("{id}.opus"));

        if compress_audio(&temp_path, &compressed_path).await {
            match fs::metadata(&compressed_path).await {
                // If the re-encoded file is bigger than the original (can happen cuz
                // it's opus at 128kbps), just keep the original one
                Ok(metadata) if metadata.len() > 0 && metadata.len() < size => {
                    match fs::rename(&compressed_path, &temp_path).await {
                        Ok(_) => size = metadata.len(),
                        Err(error) => {
                            eprintln!("Failed replacing file with compressed audio: {error}");
                            let _ = fs::remove_file(&compressed_path).await;
                        }
                    }
                }
                _ => {
                    let _ = fs::remove_file(&compressed_path).await;
                }
            }
        } else {
            // If compression failed just keep the original file
            let _ = fs::remove_file(&compressed_path).await;
        }
    }

    // First try writing the file to its actual destination
    let final_path = state.storage_path.join(&id);
    match fs::rename(&temp_path, &final_path).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::CrossesDevices => {
            let temp_path_copy = temp_path.clone();
            let final_path_copy = final_path.clone();

            match spawn_blocking(move || reflink_or_copy(&temp_path_copy, &final_path_copy)).await {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    eprintln!("Failed to copy file: {error}");
                    let _ = fs::remove_file(&temp_path).await;
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({
                            "error": "Failed uploading your file",
                            "id": null
                        }))
                    );
                }
                Err(error) => {
                    eprintln!("Failed copying file in blocking task: {error}");
                    let _ = fs::remove_file(&temp_path).await;
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({
                            "error": "Failed uploading your file",
                            "id": null
                        }))
                    );
                }
            }

            let _ = fs::remove_file(&temp_path).await;
        }
        Err(error) => {
            eprintln!("Failed to move file: {error}");
            let _ = fs::remove_file(&temp_path).await;
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "error": "Failed uploading your file",
                    "id": null
                }))
            );
        }
    }

    // Check if a file with the same hash doesn't already exist after all of that
    match db::hash_exists(&state.connection, &hash).await {
        Ok(Some(existing_id)) => {
            let _ = fs::remove_file(&final_path).await;
            return (
                StatusCode::OK,
                Json(json!({
                    "error": null,
                    "id": existing_id
                }))
            );
        }
        Ok(None) => {}
        Err(error) => {
            eprintln!("Failed to check for existing hash: {error}");
            let _ = fs::remove_file(&final_path).await;
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "error": "Failed uploading your file",
                    "id": null
                }))
            );
        }
    }

    match db::add_file(&state.connection, &db::File { id: id.clone(), hash: hash.clone(), size }).await {
        Ok(true) => {}
        Ok(false) => {
            let _ = fs::remove_file(&final_path).await;
            let original_id = db::hash_exists(&state.connection, &hash).await
                .ok().flatten().unwrap_or(id);

            return (
                StatusCode::OK,
                Json(json!({
                    "error": null,
                    "id": original_id
                }))
            );
        }
        Err(error) => {
            eprintln!("Failed to add file to database: {error}");
            let _ = fs::remove_file(&final_path).await;
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "error": "Failed uploading your file",
                    "id": null
                }))
            );
        }
    }

    println!("New file: {id}");
    (
        StatusCode::OK,
        Json(json!({
            "error": null,
            "id": id
        }))
    )
}

#[cfg(test)]
mod tests {
    use super::{is_public_ip, validate_link_url};
    use std::net::IpAddr;

    fn ip(value: &str) -> IpAddr {
        value.parse().expect("valid IP literal in test")
    }

    #[test]
    fn globally_routable_addresses_are_public() {
        assert!(is_public_ip(ip("8.8.8.8")));
        assert!(is_public_ip(ip("1.1.1.1")));
        assert!(is_public_ip(ip("93.184.216.34")));
        assert!(is_public_ip(ip("2606:2800:220:1:248:1893:25c8:1946")));
    }

    #[test]
    fn private_loopback_and_link_local_addresses_are_rejected() {
        // IPv4 private, loopback, link-local (cloud metadata) and unspecified
        assert!(!is_public_ip(ip("127.0.0.1")));
        assert!(!is_public_ip(ip("10.0.0.1")));
        assert!(!is_public_ip(ip("172.16.0.1")));
        assert!(!is_public_ip(ip("192.168.1.1")));
        assert!(!is_public_ip(ip("169.254.169.254")));
        assert!(!is_public_ip(ip("0.0.0.0")));
        // 198.18.0.0/15 benchmarking
        assert!(!is_public_ip(ip("198.18.0.1")));
        assert!(!is_public_ip(ip("198.19.255.255")));

        // IPv6 loopback, unique-local and link-local
        assert!(!is_public_ip(ip("::1")));
        assert!(!is_public_ip(ip("fc00::1")));
        assert!(!is_public_ip(ip("fe80::1")));
        // NAT64 (64:ff9b::/96) and 6to4 (2002::/16) transition prefixes
        assert!(!is_public_ip(ip("64:ff9b::1")));
        assert!(!is_public_ip(ip("2002:c0a8:101::")));
    }

    // validate_link_url with allow_private=true skips the DNS lookup, so these
    // exercise scheme/host validation without any network access.
    #[tokio::test]
    async fn link_url_rejects_non_http_schemes_and_bad_urls() {
        assert!(validate_link_url("ftp://example.com", true).await.is_err());
        assert!(validate_link_url("file:///etc/passwd", true).await.is_err());
        assert!(validate_link_url("gopher://127.0.0.1/", true).await.is_err());
        assert!(validate_link_url("not a url", true).await.is_err());
        assert!(validate_link_url("http://", true).await.is_err());
    }

    #[tokio::test]
    async fn link_url_accepts_http_and_https_with_a_host() {
        assert!(validate_link_url("https://example.com/path", true).await.is_ok());
        assert!(validate_link_url("http://example.com:8080/", true).await.is_ok());
    }

    // IPv6 literals must not be rejected just because host_str() wraps them in
    // brackets. These resolve as IP literals (loopback/public), no DNS needed.
    #[tokio::test]
    async fn link_url_handles_ipv6_literals() {
        assert!(validate_link_url("http://[2001:4860:4860::8888]/", false).await.is_ok());
        assert!(validate_link_url("http://[::1]/", false).await.is_err());
        assert!(validate_link_url("http://[fe80::1]/", false).await.is_err());
    }

    // Exercises the connect-time resolver directly. "localhost" resolves to
    // 127.0.0.1/::1, which are not publicly routable.
    #[tokio::test]
    async fn resolver_only_returns_public_addresses() {
        use reqwest::dns::{Name, Resolve};
        use std::str::FromStr;

        let strict = super::PublicOnlyResolver { allow_private: false };
        let name = Name::from_str("localhost").unwrap();
        assert!(strict.resolve(name).await.is_err());

        let permissive = super::PublicOnlyResolver { allow_private: true };
        let name = Name::from_str("localhost").unwrap();
        assert!(permissive.resolve(name).await.is_ok());
    }
}