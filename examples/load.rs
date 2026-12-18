//! Load generator: many CI runners installing the same lock file through a
//! running Vectra npm proxy.
//!
//! ```text
//! cargo run --release --example load -- <package-lock.json> <base-url> <token> \
//!     [--clients 20] [--rounds 1] [--sockets 16] [--metadata]
//! cargo run --release --example load -- <paths.txt> <base-url> <token> [--accept <type>] ...
//! ```
//!
//! Any other format: give a text file with one request path per line (for
//! example `/pypi/simple/requests/` or `/cargo/index/se/rd/serde`), taken from
//! what a real client fetched, and the `Accept` header its client sends.
//!
//! Each client has its own connection pool and up to `--sockets` requests in
//! flight (npm's default `maxsockets` is 15–16). By default a client fetches
//! every tarball `npm ci` would download on this machine (lock file entries
//! whose `os`, `cpu` and `libc` match linux/x64/glibc); with `--metadata` it
//! fetches each package's abbreviated metadata instead, as `npm install`
//! without a lock file does. Tarball URLs are taken from the lock file and
//! re-pointed at `<base-url>`. Bodies are read in full; latency is time to the
//! last byte.

use std::time::{Duration, Instant};

use futures_util::{stream, StreamExt};

struct Options {
    lockfile: String,
    base: String,
    token: String,
    clients: usize,
    rounds: usize,
    sockets: usize,
    metadata: bool,
    accept: Option<String>,
}

fn options() -> Result<Options, String> {
    let mut args = std::env::args().skip(1);
    let usage = "usage: load <package-lock.json | paths.txt> <base-url> <token> [--clients N] [--rounds N] [--sockets N] [--metadata] [--accept TYPE]";
    let (Some(lockfile), Some(base), Some(token)) = (args.next(), args.next(), args.next()) else {
        return Err(usage.to_owned());
    };
    let mut options = Options {
        lockfile,
        base: base.trim_end_matches('/').to_owned(),
        token,
        clients: 20,
        rounds: 1,
        sockets: 16,
        metadata: false,
        accept: None,
    };
    while let Some(flag) = args.next() {
        let mut number = || args.next().and_then(|value| value.parse().ok()).ok_or(usage.to_owned());
        match flag.as_str() {
            "--clients" => options.clients = number()?,
            "--rounds" => options.rounds = number()?,
            "--sockets" => options.sockets = number()?,
            "--metadata" => options.metadata = true,
            "--accept" => options.accept = Some(args.next().ok_or(usage.to_owned())?),
            _ => return Err(usage.to_owned()),
        }
    }
    Ok(options)
}

/// What one install requests: tarball paths for `npm ci`, metadata paths for
/// `npm install`.
fn request_paths(lockfile: &serde_json::Value, metadata: bool) -> Vec<String> {
    let matches = |entry: &serde_json::Value, key: &str, wanted: &str| {
        entry[key].as_array().is_none_or(|values| values.iter().any(|value| value == wanted))
    };
    let Some(packages) = lockfile["packages"].as_object() else { return Vec::new() };
    packages
        .iter()
        .filter(|(path, _)| !path.is_empty())
        .filter(|(_, entry)| matches(entry, "os", "linux") && matches(entry, "cpu", "x64") && matches(entry, "libc", "glibc"))
        .filter_map(|(path, entry)| {
            if metadata {
                let name = path.rsplit_once("node_modules/").map_or(path.as_str(), |(_, name)| name);
                Some(format!("/npm/{}", name.replace('/', "%2f")))
            } else {
                let resolved = entry["resolved"].as_str()?;
                Some(resolved[resolved.find("/npm/")?..].to_owned())
            }
        })
        .collect()
}

struct Sample {
    latency: Duration,
    bytes: usize,
    ok: bool,
}

async fn fetch(client: &reqwest::Client, url: String, token: &str, accept: Option<&str>) -> Sample {
    let started = Instant::now();
    let mut request = client.get(&url).bearer_auth(token);
    if let Some(accept) = accept {
        request = request.header("accept", accept);
    }
    let (ok, bytes) = match request.send().await {
        Ok(response) => {
            let ok = response.status().is_success();
            (ok, response.bytes().await.map_or(0, |body| body.len()))
        }
        Err(_) => (false, 0),
    };
    Sample { latency: started.elapsed(), bytes, ok: ok && bytes > 0 }
}

#[tokio::main]
async fn main() {
    let options = match options() {
        Ok(options) => options,
        Err(usage) => {
            eprintln!("{usage}");
            std::process::exit(2);
        }
    };
    let text = std::fs::read_to_string(&options.lockfile).unwrap_or_else(|_| panic!("cannot read {}", options.lockfile));
    let (paths, kind) = if options.lockfile.ends_with(".json") {
        let lockfile: serde_json::Value = serde_json::from_str(&text).unwrap_or_else(|_| panic!("{} is not JSON", options.lockfile));
        let kind = if options.metadata { "npm metadata" } else { "npm tarball" };
        (request_paths(&lockfile, options.metadata), kind)
    } else {
        (text.lines().map(str::trim).filter(|line| !line.is_empty()).map(str::to_owned).collect(), "listed")
    };
    let accept = options.accept.clone().or_else(|| options.metadata.then(|| "application/vnd.npm.install-v1+json".to_owned()));
    println!(
        "{} clients x {} rounds x {} {kind} requests, {} in flight per client",
        options.clients,
        options.rounds,
        paths.len(),
        options.sockets
    );

    let started = Instant::now();
    let clients = (0..options.clients).map(|_| {
        let client = reqwest::Client::builder().no_proxy().build().expect("http client");
        let urls: Vec<String> = (0..options.rounds)
            .flat_map(|_| paths.iter().map(|path| format!("{}{path}", options.base)))
            .collect();
        let (token, accept, sockets) = (options.token.clone(), accept.clone(), options.sockets);
        tokio::spawn(async move {
            let install_started = Instant::now();
            let samples: Vec<Sample> = stream::iter(urls)
                .map(|url| fetch(&client, url, &token, accept.as_deref()))
                .buffer_unordered(sockets)
                .collect()
                .await;
            (install_started.elapsed(), samples)
        })
    });
    let mut installs = Vec::new();
    let mut samples = Vec::new();
    for client in clients.collect::<Vec<_>>() {
        let (elapsed, client_samples) = client.await.expect("client task");
        installs.push(elapsed);
        samples.extend(client_samples);
    }
    let wall = started.elapsed();

    let errors = samples.iter().filter(|sample| !sample.ok).count();
    let bytes: usize = samples.iter().map(|sample| sample.bytes).sum();
    let mut latencies: Vec<Duration> = samples.iter().map(|sample| sample.latency).collect();
    latencies.sort();
    installs.sort();
    let percentile = |values: &[Duration], p: f64| {
        values.get(((values.len() as f64 * p).ceil() as usize).saturating_sub(1)).copied().unwrap_or_default()
    };
    println!(
        "requests {}  errors {}  wall {:.2} s  {:.0} req/s  {:.0} MiB/s",
        samples.len(),
        errors,
        wall.as_secs_f64(),
        samples.len() as f64 / wall.as_secs_f64(),
        bytes as f64 / wall.as_secs_f64() / 1_048_576.0
    );
    println!(
        "request latency  p50 {:?}  p95 {:?}  p99 {:?}  max {:?}",
        percentile(&latencies, 0.50),
        percentile(&latencies, 0.95),
        percentile(&latencies, 0.99),
        latencies.last().copied().unwrap_or_default()
    );
    println!(
        "per-client install  p50 {:?}  p95 {:?}  max {:?}",
        percentile(&installs, 0.50),
        percentile(&installs, 0.95),
        installs.last().copied().unwrap_or_default()
    );
    if errors > 0 {
        std::process::exit(1);
    }
}
