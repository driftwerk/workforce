//! A git remote for tests, over plain HTTP, that fails as it is told to.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use super::git_ops::run_git;

/// How the remote answers.
#[derive(Clone, Copy)]
pub(crate) enum Fault {
    /// The first `times` fetches are answered `status`.
    Status { times: usize, status: u16 },
    /// Each answer comes five bytes at a time, this far apart.
    Trickle(Duration),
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
                    return StatusCode::from_u16(status).unwrap().into_response();
                }
            }
        }
        let Ok(bytes) = std::fs::read(remote.bare.join(path)) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let Fault::Trickle(apart) = remote.fault else {
            return bytes.into_response();
        };
        let pieces: Vec<Bytes> = bytes.chunks(5).map(Bytes::copy_from_slice).collect();
        let slow = futures::stream::unfold(pieces.into_iter(), move |mut rest| async move {
            let piece = rest.next()?;
            tokio::time::sleep(apart).await;
            Some((Ok::<_, std::io::Error>(piece), rest))
        });
        Body::from_stream(slow).into_response()
    }
}
