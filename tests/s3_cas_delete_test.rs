//! Issue #724 — the S3 conditional (compare-and-swap) delete.
//!
//! The mount must never delete an object generation the caller never
//! observed. `unlink` on a file whose ETag changed since the last
//! stat has to fail with a conflict instead of removing the newer
//! object — the user asked to delete *the file they saw*, not
//! *whatever happens to sit at that key now*.
//!
//! The test drives a minimal in-process S3 server (path-style,
//! `http://127.0.0.1:<port>/test-bucket/<key>`) that implements the
//! slice of the S3 API the mount uses — HEAD (stat), GET (read),
//! PUT (write) and DELETE — and that honours `If-Match` on DELETE
//! the way AWS S3 does:
//!
//!   * `If-Match` matches → 204 No Content
//!   * `If-Match` differs → 412 Precondition Failed
//!     (`<Code>PreconditionFailed</Code>`, which opendal maps to
//!     `ErrorKind::ConditionNotMatch`)
//!   * target missing → 404 (`<Code>NoSuchKey</Code>`)
//!
//! The server is deliberately dumb about everything else — the test
//! only needs the delete contract to be honest.

use mntrs::core_fs::CoreFilesystem;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// The bucket the fake server serves.
const BUCKET: &str = "test-bucket";

// ── the fake S3 server ─────────────────────────────────────────────

#[derive(Clone, Debug)]
struct FakeObject {
    body: Vec<u8>,
    /// The entity tag in S3's quoted form (`"abc123"`). opendal's
    /// S3 parser keeps the quotes, which is exactly the form the
    /// `If-Match` header expects — so the value goes on the wire
    /// verbatim.
    etag: String,
    last_modified: String,
}

/// One logged request: (method, target, if-match).
type ReqLog = Arc<Mutex<Vec<(String, String, Option<String>)>>>;

#[derive(Clone)]
struct ServerState {
    objects: Arc<Mutex<HashMap<String, FakeObject>>>,
    log: ReqLog,
    generation: Arc<AtomicU64>,
}

impl ServerState {
    /// Store an object directly, bypassing HTTP — this models a
    /// writer that replaces the object behind the mount's back.
    fn put_direct(&self, key: &str, body: &[u8]) -> String {
        let generation = self.generation.fetch_add(1, Ordering::Relaxed);
        let etag = format!("\"{:016x}-{}\"", fnv1a(body), generation);
        self.objects.lock().unwrap().insert(
            key.to_string(),
            FakeObject {
                body: body.to_vec(),
                etag: etag.clone(),
                last_modified: "Mon, 01 Jan 2024 00:00:00 GMT".to_string(),
            },
        );
        etag
    }

    fn dispatch(
        &self,
        method: &str,
        target: &str,
        if_match: Option<&str>,
        body: Vec<u8>,
    ) -> Vec<u8> {
        let (path, query) = match target.split_once('?') {
            Some((p, q)) => (p.to_string(), q.to_string()),
            None => (target.to_string(), String::new()),
        };
        if method == "GET" && query.contains("list-type") {
            return self.list_objects(&query);
        }
        let Some(key) = key_from_path(&path) else {
            return http_response(
                404,
                "Not Found",
                &[],
                &error_body("NoSuchKey", "The specified key does not exist."),
                true,
                0,
            );
        };
        match method {
            "HEAD" => self.head_object(&key),
            "GET" => self.get_object(&key),
            "PUT" => self.put_object(&key, body),
            "DELETE" => self.delete_object(&key, if_match),
            _ => http_response(405, "Method Not Allowed", &[], &[], true, 0),
        }
    }

    fn head_object(&self, key: &str) -> Vec<u8> {
        let objects = self.objects.lock().unwrap();
        match objects.get(key) {
            Some(obj) => http_response(
                200,
                "OK",
                &[
                    ("ETag", obj.etag.clone()),
                    ("Last-Modified", obj.last_modified.clone()),
                    ("Accept-Ranges", "bytes".to_string()),
                ],
                &[],
                false,
                obj.body.len(),
            ),
            None => http_response(
                404,
                "Not Found",
                &[],
                &error_body("NoSuchKey", "The specified key does not exist."),
                false,
                0,
            ),
        }
    }

    fn get_object(&self, key: &str) -> Vec<u8> {
        let objects = self.objects.lock().unwrap();
        match objects.get(key) {
            Some(obj) => http_response(
                200,
                "OK",
                &[
                    ("ETag", obj.etag.clone()),
                    ("Last-Modified", obj.last_modified.clone()),
                ],
                &obj.body,
                true,
                obj.body.len(),
            ),
            None => http_response(
                404,
                "Not Found",
                &[],
                &error_body("NoSuchKey", "The specified key does not exist."),
                true,
                0,
            ),
        }
    }

    fn put_object(&self, key: &str, body: Vec<u8>) -> Vec<u8> {
        let etag = self.put_direct(key, &body);
        http_response(200, "OK", &[("ETag", etag)], &[], true, 0)
    }

    /// The heart of the test: a DELETE that carries `If-Match`.
    ///
    /// * match → 204, the object is gone
    /// * mismatch → 412 `PreconditionFailed` (opendal turns this
    ///   into `ErrorKind::ConditionNotMatch`)
    /// * missing target → 404 `NoSuchKey`; with `If-Match` present
    ///   opendal maps that to `ConditionNotMatch` as well ("delete
    ///   precondition requires a live target")
    fn delete_object(&self, key: &str, if_match: Option<&str>) -> Vec<u8> {
        let mut objects = self.objects.lock().unwrap();
        let Some(obj) = objects.get(key) else {
            let body = error_body("NoSuchKey", "The specified key does not exist.");
            let len = body.len();
            return http_response(404, "Not Found", &[], &body, true, len);
        };
        if let Some(condition) = if_match
            && !etag_eq(&obj.etag, condition)
        {
            let body = error_body(
                "PreconditionFailed",
                "At least one of the pre-conditions you specified did not hold",
            );
            let len = body.len();
            return http_response(412, "Precondition Failed", &[], &body, true, len);
        }
        objects.remove(key);
        http_response(204, "No Content", &[], &[], true, 0)
    }

    /// A `ListObjectsV2` answer — enough for the mount's directory
    /// probes (opendal's `SimulateLayer` asks for a one-entry page
    /// when it resolves an implicit directory).
    fn list_objects(&self, query: &str) -> Vec<u8> {
        let prefix = query
            .split('&')
            .find_map(|kv| kv.strip_prefix("prefix="))
            .map(percent_decode)
            .unwrap_or_default();
        let mut contents = String::new();
        let objects = self.objects.lock().unwrap();
        let mut keys: Vec<&String> = objects.keys().collect();
        keys.sort();
        for key in keys {
            if !key.starts_with(&prefix) {
                continue;
            }
            let obj = &objects[key];
            contents.push_str(&format!(
                "<Contents><Key>{}</Key><LastModified>{}</LastModified>\
                 <ETag>{}</ETag><Size>{}</Size><StorageClass>STANDARD</StorageClass></Contents>",
                key,
                obj.last_modified,
                obj.etag,
                obj.body.len()
            ));
        }
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <ListBucketResult><Name>{BUCKET}</Name><Prefix>{prefix}</Prefix>\
             <KeyCount>{}</KeyCount><MaxKeys>1000</MaxKeys><IsTruncated>false</IsTruncated>\
             {contents}</ListBucketResult>",
            objects.len()
        );
        http_response(200, "OK", &[], xml.as_bytes(), true, xml.len())
    }
}

/// A running fake S3 server.
struct FakeS3 {
    addr: SocketAddr,
    state: ServerState,
}

impl FakeS3 {
    fn start() -> FakeS3 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake s3");
        let addr = listener.local_addr().expect("local addr");
        let state = ServerState {
            objects: Arc::new(Mutex::new(HashMap::new())),
            log: Arc::new(Mutex::new(Vec::new())),
            generation: Arc::new(AtomicU64::new(0)),
        };
        let accept_state = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let conn_state = accept_state.clone();
                std::thread::spawn(move || handle_connection(stream, conn_state));
            }
        });
        FakeS3 { addr, state }
    }

    /// Replace the object at `key` without going through the mount —
    /// what another writer (another host, another process) does.
    fn replace(&self, key: &str, body: &[u8]) -> String {
        self.state.put_direct(key, body)
    }

    fn object_exists(&self, key: &str) -> bool {
        self.state.objects.lock().unwrap().contains_key(key)
    }

    fn object_etag(&self, key: &str) -> Option<String> {
        self.state
            .objects
            .lock()
            .unwrap()
            .get(key)
            .map(|o| o.etag.clone())
    }

    /// Every request the server saw, in order.
    fn requests(&self) -> Vec<(String, String, Option<String>)> {
        self.state.log.lock().unwrap().clone()
    }
}

fn handle_connection(stream: TcpStream, state: ServerState) {
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_half);
    let mut writer = stream;
    loop {
        let mut request_line = String::new();
        match reader.read_line(&mut request_line) {
            Ok(0) => return,
            Ok(_) => {}
            Err(_) => return,
        }
        if request_line.trim().is_empty() {
            continue;
        }
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let target = parts.next().unwrap_or_default().to_string();

        let mut headers: HashMap<String, String> = HashMap::new();
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => return,
                Ok(_) => {}
                Err(_) => return,
            }
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        let len: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut body = vec![0u8; len];
        if len > 0 && reader.read_exact(&mut body).is_err() {
            return;
        }

        let if_match = headers.get("if-match").cloned();
        state
            .log
            .lock()
            .unwrap()
            .push((method.clone(), target.clone(), if_match.clone()));

        let response = state.dispatch(&method, &target, if_match.as_deref(), body);
        if writer.write_all(&response).is_err() {
            return;
        }
        let _ = writer.flush();
        // `Connection: close` — one request per connection.
        return;
    }
}

fn http_response(
    status: u16,
    reason: &str,
    headers: &[(&str, String)],
    body: &[u8],
    with_body: bool,
    content_length: usize,
) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status} {reason}\r\n");
    for (k, v) in headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str(&format!("Content-Length: {content_length}\r\n"));
    out.push_str("Connection: close\r\n\r\n");
    let mut bytes = out.into_bytes();
    if with_body {
        bytes.extend_from_slice(body);
    }
    bytes
}

fn error_body(code: &str, message: &str) -> Vec<u8> {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <Error><Code>{code}</Code><Message>{message}</Message></Error>"
    )
    .into_bytes()
}

/// `/test-bucket/a.txt` → `a.txt`.
fn key_from_path(path: &str) -> Option<String> {
    let trimmed = path.trim_start_matches('/');
    let prefix = format!("{BUCKET}/");
    let rest = trimmed.strip_prefix(prefix.as_str())?;
    Some(percent_decode(rest))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(b) = u8::from_str_radix(hex, 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Compare two entity tags, tolerating a missing pair of quotes
/// (S3 always sends the quoted form; a hand-written client may not).
fn etag_eq(a: &str, b: &str) -> bool {
    let strip = |s: &str| s.trim().trim_matches('"').to_string();
    strip(a) == strip(b)
}

/// FNV-1a — the fake server's stand-in for S3's md5 ETag.
fn fnv1a(data: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in data {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

// ── the mount under test ───────────────────────────────────────────

/// An S3 operator wired to the fake server.
fn s3_operator(addr: SocketAddr) -> opendal::Operator {
    let s3 = opendal::services::S3::default()
        .bucket(BUCKET)
        .endpoint(&format!("http://{addr}"))
        .region("us-east-1")
        .access_key_id("mntrs-test")
        .secret_access_key("mntrs-test")
        .skip_signature()
        .disable_config_load()
        .disable_ec2_metadata();
    opendal::Operator::new(s3).expect("build s3 operator")
}

/// The mount plus the fake server it talks to.
struct Harness {
    server: FakeS3,
    fs: mntrs::MntrsFs,
    _cache: tempfile::TempDir,
}

impl Harness {
    fn new() -> Harness {
        let server = FakeS3::start();
        let op = s3_operator(server.addr);
        let cache = tempfile::tempdir().expect("tempdir");
        let fs = mntrs::new_test_fs(op, cache.path().to_path_buf());
        fs.init().expect("init");
        Harness {
            server,
            fs,
            _cache: cache,
        }
    }
}

// ── the tests ──────────────────────────────────────────────────────

/// The core criterion: an object that changed since the caller
/// observed it must NOT be deleted.
#[test]
fn unlink_refuses_to_delete_a_replaced_object() {
    let h = Harness::new();

    // Generation 1 — the caller sees this one.
    let first = h.server.replace("a.txt", b"first generation");
    h.fs.lookup(1, "a.txt")
        .expect("lookup observes generation 1");

    // Somebody else replaces the object behind the mount's back.
    let second = h.server.replace("a.txt", b"second generation");
    assert_ne!(first, second, "the rewrite must change the ETag");

    let err =
        h.fs.unlink(1, "a.txt")
            .expect_err("unlink must refuse to delete the new generation");
    assert_eq!(
        err.kind(),
        std::io::ErrorKind::WouldBlock,
        "a changed object must surface as a retryable conflict, got: {err}"
    );

    assert!(
        h.server.object_exists("a.txt"),
        "the new generation must survive the refused delete"
    );
    assert_eq!(
        h.server.object_etag("a.txt").as_deref(),
        Some(second.as_str()),
        "the surviving object must still be the new generation"
    );
    assert!(
        !h.server
            .requests()
            .iter()
            .any(|(method, _, _)| method == "DELETE"),
        "the refused delete must not issue a DELETE at all"
    );
}

/// An object that did *not* change is deleted exactly as before —
/// and the delete carries the observed generation as `If-Match`.
#[test]
fn unlink_deletes_an_unchanged_object() {
    let h = Harness::new();
    let etag = h.server.replace("a.txt", b"only generation");
    h.fs.lookup(1, "a.txt").expect("lookup");

    h.fs.unlink(1, "a.txt").expect("unlink must succeed");

    assert!(
        !h.server.object_exists("a.txt"),
        "the object must be gone from the backend"
    );
    let conditional = h
        .server
        .requests()
        .into_iter()
        .filter(|(method, _, _)| method == "DELETE")
        .any(|(_, _, if_match)| if_match.as_deref().is_some_and(|cond| etag_eq(cond, &etag)));
    assert!(
        conditional,
        "the delete must carry the observed generation as If-Match"
    );
}

/// The retry after a conflict deletes the current version — the
/// conflict must not turn into a permanent "cannot delete".
#[test]
fn unlink_retry_after_conflict_deletes_the_current_version() {
    let h = Harness::new();

    h.server.replace("a.txt", b"first generation");
    h.fs.lookup(1, "a.txt").expect("lookup");
    h.server.replace("a.txt", b"second generation");

    let err = h.fs.unlink(1, "a.txt").expect_err("first unlink conflicts");
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);

    // The user retries: the conflict cleared the recorded
    // generation, so the retry deletes whatever is there now.
    h.fs.unlink(1, "a.txt")
        .expect("the retry must delete the current version");
    assert!(
        !h.server.object_exists("a.txt"),
        "the retry must remove the object"
    );
}

/// A file the mount never observed keeps today's behaviour: no
/// ETag, no `If-Match`, plain delete.
#[test]
fn unlink_without_a_observed_generation_is_a_plain_delete() {
    let h = Harness::new();
    h.server.replace("a.txt", b"never observed");

    // No lookup → no recorded generation → no conditional delete.
    h.fs.unlink(1, "a.txt").expect("unlink must succeed");

    assert!(!h.server.object_exists("a.txt"));
    let unconditional = h
        .server
        .requests()
        .into_iter()
        .filter(|(method, _, _)| method == "DELETE")
        .all(|(_, _, if_match)| if_match.is_none());
    assert!(
        unconditional,
        "a delete without an observed generation must not carry If-Match"
    );
}

/// Non-S3 backends are untouched: the conditional delete is only
/// attempted when the backend advertises it.
#[test]
fn non_s3_backend_is_unaffected() {
    let op = opendal::Operator::new(opendal::services::Memory::default()).expect("memory operator");
    let cache = tempfile::tempdir().expect("tempdir");
    let fs = mntrs::new_test_fs(op.clone(), cache.path().to_path_buf());

    assert!(
        !op.info().capability().delete_with_if_match(),
        "the memory backend must not advertise a conditional delete"
    );

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(op.write("a.txt", "hello")).expect("write");
    fs.lookup(1, "a.txt").expect("lookup");
    fs.unlink(1, "a.txt").expect("unlink must succeed");
    assert!(
        rt.block_on(op.stat("a.txt")).is_err(),
        "the object must be gone from the backend"
    );
}
