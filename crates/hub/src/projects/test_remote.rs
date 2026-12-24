//! A git remote for tests, over plain HTTP, that fails as it is told to.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::header::{CONTENT_ENCODING, CONTENT_TYPE};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Child;

use super::git_ops::run_git;
use crate::git_hardening::hardened_git;

/// How the remote answers.
#[derive(Clone, Copy)]
pub(crate) enum Fault {
    /// The first `times` fetches are answered `status`.
    Status { times: usize, status: u16 },
    /// A real `git upload-pack` answers, and is this long in preparing its
    /// pack, sending only its keepalives, five seconds apart.
    SlowPack(Duration),
    /// The first fetch is answered 500, and no later one at all.
    FailsThenHangs,
}

#[derive(Clone)]
pub(crate) struct Remote {
    pub url: String,
    bare: PathBuf,
    fault: Fault,
    fetches: Arc<AtomicUsize>,
}

async fn git(cwd: &Path, args: &[&str]) {
    run_git(Some(cwd), args, None).await.unwrap();
}

impl Remote {
    /// A remote of one commit on `main`, kept under `dir`, and a clone of it
    /// at `dest` that is one commit behind.
    pub async fn behind(dir: &Path, dest: &Path, fault: Fault) -> Self {
        let bare = dir.join("origin.git");
        let seed = dir.join("seed");
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "--bare", "--initial-branch=main"]).await;
        git(dir, &["clone", &bare.to_string_lossy(), "seed"]).await;
        std::fs::write(seed.join("README"), "one").unwrap();
        git(&seed, &["add", "."]).await;
        git(&seed, &["commit", "-m", "one"]).await;
        git(&seed, &["push", "origin", "HEAD:main"]).await;
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        git(
            dir,
            &["clone", &bare.to_string_lossy(), &dest.to_string_lossy()],
        )
        .await;
        std::fs::write(seed.join("README"), "two").unwrap();
        git(&seed, &["commit", "-am", "two"]).await;
        git(&seed, &["push", "origin", "HEAD:main"]).await;
        git(&bare, &["update-server-info"]).await;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let remote = Self {
            url: format!("http://{}/repo.git", listener.local_addr().unwrap()),
            bare,
            fault,
            fetches: Arc::default(),
        };
        git(dest, &["remote", "set-url", "origin", &remote.url]).await;
        let router = axum::Router::new()
            .fallback(Self::answer)
            .with_state(remote.clone());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        remote
    }

    /// How many fetches have asked the remote for its refs.
    pub fn fetches(&self) -> usize {
        self.fetches.load(Ordering::SeqCst)
    }

    async fn answer(State(remote): State<Remote>, request: Request) -> Response {
        let path = request.uri().path().trim_start_matches("/repo.git/");
        if path == "info/refs" {
            let before = remote.fetches.fetch_add(1, Ordering::SeqCst);
            if let Fault::Status { times, status } = remote.fault {
                if before < times {
                    // Git repeats a plain-text body as the remote's words.
                    // It is a made-up token, to be kept out of logs.
                    let said = concat!("ghp_AB", "CDEFGHIJKLMNOPQRSTUVWXYZabcdefghij1234");
                    return (StatusCode::from_u16(status).unwrap(), said).into_response();
                }
            }
        }
        if matches!(remote.fault, Fault::FailsThenHangs) && path == "info/refs" {
            if remote.fetches() == 1 {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            std::future::pending::<()>().await;
        }
        if let Fault::SlowPack(busy) = remote.fault {
            let path = path.to_owned();
            return remote.upload_pack(&path, busy, request).await;
        }
        match std::fs::read(remote.bare.join(path)) {
            Ok(bytes) => bytes.into_response(),
            Err(_) => StatusCode::NOT_FOUND.into_response(),
        }
    }

    /// Git's smart protocol, as `git upload-pack` speaks it.
    async fn upload_pack(&self, path: &str, busy: Duration, request: Request) -> Response {
        if path == "info/refs" {
            let refs = hardened_git()
                .args(["upload-pack", "--stateless-rpc", "--advertise-refs"])
                .arg(&self.bare)
                .output()
                .await
                .unwrap();
            let mut body = b"001e# service=git-upload-pack\n0000".to_vec();
            body.extend(refs.stdout);
            let kind = "application/x-git-upload-pack-advertisement";
            return ([(CONTENT_TYPE, kind)], body).into_response();
        }
        let gzipped = request.headers().contains_key(CONTENT_ENCODING);
        let mut asked = axum::body::to_bytes(request.into_body(), usize::MAX)
            .await
            .unwrap();
        if gzipped {
            let mut gzip = tokio::process::Command::new("gzip");
            gzip.arg("-dc");
            let mut gzip = piped(gzip, &asked).await;
            let mut plain = Vec::new();
            let mut out = gzip.stdout.take().unwrap();
            out.read_to_end(&mut plain).await.unwrap();
            asked = plain.into();
        }
        let hook = self.bare.join("slow-pack.sh");
        let script = format!("sleep {}\nexec \"$@\"\n", busy.as_secs());
        std::fs::write(&hook, script).unwrap();
        let mut pack = hardened_git();
        pack.arg("-c")
            .arg(format!("uploadpack.packObjectsHook=sh {}", hook.display()))
            .args(["upload-pack", "--stateless-rpc"])
            .arg(&self.bare);
        let child = piped(pack, &asked).await;
        let said = futures::stream::unfold(child, |mut child| async move {
            let mut bytes = vec![0; 16 * 1024];
            let n = child.stdout.as_mut()?.read(&mut bytes).await.ok()?;
            bytes.truncate(n);
            (n > 0).then(|| (Ok::<_, std::io::Error>(Bytes::from(bytes)), child))
        });
        let kind = "application/x-git-upload-pack-result";
        ([(CONTENT_TYPE, kind)], Body::from_stream(said)).into_response()
    }
}

/// `command`, started and given `input`.
async fn piped(mut command: tokio::process::Command, input: &[u8]) -> Child {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input).await.unwrap();
    child
}
