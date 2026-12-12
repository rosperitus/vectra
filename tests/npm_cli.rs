//! End-to-end check of the npm proxy with the real npm CLI and the public
//! registry. Requires network access and `npm`.
//!
//! The test is opt-in because it depends on an external service:
//!
//! ```bash
//! VECTRA_NPM_E2E=1 cargo test --test npm_cli -- --nocapture
//! ```

use std::{
    net::TcpListener,
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::Duration,
};

use serde_json::json;
use tempfile::TempDir;

struct VectraServer {
    child: Child,
}

impl Drop for VectraServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn npm_install_through_proxy() {
    if std::env::var("VECTRA_NPM_E2E").as_deref() != Ok("1") {
        eprintln!("skipping npm CLI test; set VECTRA_NPM_E2E=1 to run it");
        return;
    }

    let work: TempDir = tempfile::tempdir().expect("temp dir");
    let client_dir = work.path().join("client");
    std::fs::create_dir_all(&client_dir).expect("client dir");
    let npm_cache = work.path().join("npm-cache");

    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("probe port");
        listener.local_addr().expect("local addr").port()
    };
    let base = format!("http://127.0.0.1:{port}");

    let log = std::fs::File::create(work.path().join("vectra.log")).expect("server log");
    let child = Command::new(env!("CARGO_BIN_EXE_vectra"))
        .env("VECTRA_HOST", "127.0.0.1")
        .env("VECTRA_PORT", port.to_string())
        .env("VECTRA_STORAGE_PATH", work.path().join("blobs"))
        .env("VECTRA_DATABASE_PATH", work.path().join("vectra.db"))
        .env("RUST_LOG", "warn")
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()
        .expect("spawn vectra");
    let server = VectraServer { child };

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("http client");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(response) = http.get(format!("{base}/health")).send().await {
            if response.status().is_success() {
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "vectra did not become healthy; see {}",
            work.path().join("vectra.log").display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let response = http
        .post(format!("{base}/api/v1/repositories"))
        .json(&json!({
            "name": "npmjs",
            "format": "npm",
            "kind": "proxy",
            "config": {"cache": {"metadata_ttl_seconds": 2}}
        }))
        .send()
        .await
        .expect("create repository");
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert_eq!(status, 201, "create repository failed: {body}");

    let response = http
        .get(format!("{base}/npm/left-pad"))
        .send()
        .await
        .expect("metadata request");
    assert_eq!(response.status(), 200);
    let etag = response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .expect("etag header");
    let metadata: serde_json::Value = response.json().await.expect("metadata json");
    let tarball = metadata["versions"]["1.3.0"]["dist"]["tarball"]
        .as_str()
        .expect("tarball url");
    assert!(
        tarball.starts_with(&format!("{base}/npm/left-pad/-/")),
        "tarball URL is not absolute and local: {tarball}"
    );

    let response = http
        .get(format!("{base}/npm/left-pad"))
        .header(reqwest::header::IF_NONE_MATCH, etag)
        .send()
        .await
        .expect("conditional request");
    assert_eq!(response.status(), 304, "ETag revalidation failed");

    let npm = std::env::var("NPM_BIN").unwrap_or_else(|_| "npm".to_owned());
    let install_dir = client_dir.clone();
    let install = tokio::task::spawn_blocking(move || {
        Command::new(npm)
            .args(["install", "left-pad@1.3.0", "@isaacs/string-locale-compare@1.1.0"])
            .arg("--registry")
            .arg(format!("{base}/npm"))
            .arg("--cache")
            .arg(npm_cache)
            .args(["--prefer-online", "--no-audit", "--no-fund"])
            .current_dir(&install_dir)
            .output()
            .expect("run npm")
    })
    .await
    .expect("npm task");

    assert!(
        install.status.success(),
        "npm install failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&install.stdout),
        String::from_utf8_lossy(&install.stderr)
    );
    for package in ["left-pad", "@isaacs/string-locale-compare"] {
        let manifest = client_dir.join("node_modules").join(package).join("package.json");
        assert!(manifest.is_file(), "missing installed package: {}", manifest.display());
    }

    let db_path: PathBuf = work.path().join("vectra.db");
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", db_path.display()))
        .await
        .expect("open database");
    let tarballs: i64 = sqlx::query_scalar("SELECT count(*) FROM npm_tarball_cache")
        .fetch_one(&pool)
        .await
        .expect("count tarballs");
    let blobs: i64 = sqlx::query_scalar("SELECT count(*) FROM blobs")
        .fetch_one(&pool)
        .await
        .expect("count blobs");
    assert_eq!(tarballs, 2, "expected both tarballs to be cached");
    assert_eq!(blobs, 2, "expected both tarballs to be stored as blobs");
    pool.close().await;

    drop(server);
}
