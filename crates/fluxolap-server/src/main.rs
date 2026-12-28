use fluxolap_engine::AppState;
use std::path::{Path, PathBuf};
use std::future::IntoFuture;
use std::process::ExitCode;
use std::time::Duration;

/// Port defaults to 7777, the port OLAP clients traditionally expect.
/// Override with `FLUXOLAP_PORT` (`value`; unset or blank is the default).
/// Anything that isn't a port is an error, not the default: the server
/// would otherwise listen where nobody looks for it.
fn listen_port(value: Option<&str>) -> Result<u16, String> {
    match value.map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok(7777),
        Some(v) => v.parse().map_err(|_| format!("FLUXOLAP_PORT is not a port number: {v:?}")),
    }
}

/// How long a stop waits for requests that are still being answered: `FLUXOLAP_SHUTDOWN_WAIT` seconds, by default
/// 5. Then the databases are saved in any case: a client that stops reading its answer would hold the save up until
/// the server is killed (`docker stop` does that after 10 seconds).
fn shutdown_wait(value: Option<&str>) -> Result<Duration, String> {
    match value.map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok(Duration::from_secs(5)),
        Some(v) => v.parse().map(Duration::from_secs).map_err(|_| format!("FLUXOLAP_SHUTDOWN_WAIT is not a number of seconds: {v:?}")),
    }
}

/// The address to listen on: every interface (`0.0.0.0`) unless
/// `FLUXOLAP_HOST` names one, e.g. `127.0.0.1` so that only programs on
/// the same machine reach the server. fluxolap has no authentication:
/// whoever reaches the port can read and change every database.
fn listen_host() -> String {
    std::env::var("FLUXOLAP_HOST").ok().filter(|h| !h.trim().is_empty()).map_or_else(|| "0.0.0.0".to_string(), |h| h.trim().to_string())
}

/// Persistence: if set, the server loads its database registry plus
/// every registered database from this directory on startup, and saves
/// every loaded database (plus the registry) back to it on clean shutdown
/// (SIGINT/SIGTERM, or SIGPWR on Linux). Unset means fully in-memory.
/// Persistence is per-database (one file per database plus a registry
/// file, all under this directory) -- see `fluxolap_engine::state`'s doc comments for the
/// full design.
///
/// Unlike an embedding application (which can load databases on demand
/// and evict them on an idle timeout), this
/// standalone server has no idle-unload concept at all, so it simply
/// loads every registered database eagerly at startup.
fn data_dir_path() -> Option<PathBuf> {
    std::env::var_os("FLUXOLAP_DATA_DIR").map(PathBuf::from)
}

/// Whether files can be created in the data directory, by creating one. Asked
/// at the start: the server can read a directory it can't write to, and would
/// notice only when it saves, with the changes lost if that is at its stop.
fn check_writable(dir: &Path) -> std::io::Result<()> {
    let probe = dir.join(format!(".write-test.{}", std::process::id()));
    std::fs::File::create(&probe)?;
    std::fs::remove_file(&probe)
}

/// The web app (fluxoscope) to serve at `/ui`: `FLUXOLAP_UI_DIR` if set
/// (set but empty turns it off), otherwise the `ui/` folder next to the
/// fluxolap binary -- where the release tarball puts fluxoscope.
fn ui_dir() -> Option<PathBuf> {
    match std::env::var_os("FLUXOLAP_UI_DIR") {
        Some(dir) if dir.is_empty() => None,
        Some(dir) => Some(PathBuf::from(dir)),
        None => {
            let beside = std::env::current_exe().ok()?.parent()?.join("ui");
            beside.join("index.html").is_file().then_some(beside)
        }
    }
}

/// Where the example databases the API offers to import (`GET
/// /api/v1/examples`) are looked for: `FLUXOLAP_EXAMPLES`, `examples/` next
/// to the fluxolap binary (the release tarball), the Docker image's
/// examples and `target/examples` (a source checkout's build).
fn examples_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(dir) = std::env::var_os("FLUXOLAP_EXAMPLES").filter(|d| !d.is_empty()) {
        dirs.push(PathBuf::from(dir));
    }
    if let Some(exe_dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())) {
        dirs.push(exe_dir.join("examples"));
    }
    dirs.push("/usr/share/fluxolap/examples".into());
    dirs.push("target/examples".into());
    dirs
}

/// `FLUXOLAP_EXAMPLES`: a directory of per-database files (the shipped
/// example databases, built by `cargo run -p xtask -- examples`) to import
/// at startup. Each file becomes a database under its own name unless one
/// with that name already exists, so importing on every start is harmless;
/// the directory itself is only read. Unset or empty: nothing is imported.
fn import_examples(state: &AppState) {
    let Some(dir) = std::env::var_os("FLUXOLAP_EXAMPLES").filter(|d| !d.is_empty()).map(PathBuf::from) else { return };
    let mut files: Vec<PathBuf> = match std::fs::read_dir(&dir) {
        Ok(entries) => entries.flatten().map(|e| e.path()).collect(),
        Err(e) => {
            tracing::error!("can't read FLUXOLAP_EXAMPLES directory {}: {e}", dir.display());
            return;
        }
    };
    files.retain(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(".bin.zst") && n != "registry.bin.zst"));
    files.sort();
    for file in files {
        match state.import_database_file(&file) {
            Ok(Some(_)) => tracing::info!("imported example database from {}", file.display()),
            Ok(None) => tracing::info!("skipped {}: a database with its name already exists", file.display()),
            Err(e) => tracing::error!("failed to import {}: {e}", file.display()),
        }
    }
}

/// Resolves on Ctrl-C, SIGTERM, SIGPWR (Linux only), or `AppState::shutdown`
/// being notified, whichever comes first -- drives `axum::serve`'s graceful
/// shutdown, so the same save-state-if-configured sequence runs no matter
/// which of them triggered it. Unix-only is fine -- Windows is an explicit
/// non-goal (see PLAN.md).
///
/// SIGPWR is how LXC stops a container (`lxc.signal.halt`'s default), e.g.
/// `pct shutdown` on Proxmox. In a container made from the OCI image the
/// server is PID 1, and the kernel drops a signal to a namespace's init that
/// has no handler -- without this one a shutdown would time out and end in
/// a hard kill, losing everything not yet saved.
async fn shutdown_signal(state: AppState) {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.expect("failed to install Ctrl-C handler");
    };

    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(target_os = "linux")]
    let power = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::from_raw(libc::SIGPWR))
            .expect("failed to install SIGPWR handler")
            .recv()
            .await;
    };
    #[cfg(not(target_os = "linux"))]
    let power = std::future::pending::<()>();

    let requested = state.shutdown.notified();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
        _ = power => {},
        _ = requested => {},
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt::init();

    let port = match listen_port(std::env::var_os("FLUXOLAP_PORT").map(|v| v.to_string_lossy().into_owned()).as_deref()) {
        Ok(port) => port,
        Err(e) => {
            tracing::error!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let shutdown_wait = match shutdown_wait(std::env::var_os("FLUXOLAP_SHUTDOWN_WAIT").map(|v| v.to_string_lossy().into_owned()).as_deref()) {
        Ok(wait) => wait,
        Err(e) => {
            tracing::error!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let data_dir = data_dir_path();

    if let Some(dir) = data_dir.as_deref().filter(|dir| dir.is_dir()) {
        if let Err(e) = check_writable(dir) {
            tracing::error!("can't write to the data directory {}: {e} -- it has to be writable for the user the server runs as (in the Docker image: 10001)", dir.display());
            return ExitCode::FAILURE;
        }
    }
    let state = match &data_dir {
        Some(dir) => match AppState::load_from_dir(dir) {
            Ok(state) => {
                let databases = state.databases.read().unwrap_or_else(|e| e.into_inner());
                let ids: Vec<_> = databases.list_ids().collect();
                let count = ids.len();
                for id in ids {
                    if let Err(e) = state.resolve_loaded(&databases, id) {
                        tracing::error!("failed to load database {id:?} from {}: {e} -- leaving it empty", dir.display());
                    }
                }
                drop(databases);
                tracing::info!("loaded {count} database(s) from {}", dir.display());
                state
            }
            Err(e) => {
                // Not an empty server instead: it would have no data directory, so every
                // write would be lost at the next stop. (An unreadable registry doesn't
                // end up here, it is rebuilt from the database files.)
                tracing::error!("can't use the data directory {}: {e}", dir.display());
                return ExitCode::FAILURE;
            }
        },
        None => AppState::new(),
    };
    import_examples(&state);

    let host = listen_host();
    let listener = tokio::net::TcpListener::bind((host.as_str(), port))
        .await
        .unwrap_or_else(|e| panic!("failed to bind {host}:{port}: {e}"));
    tracing::info!("fluxolap listening on {host}:{port} (REST API at /api/v1, docs at /api/v1/docs)");
    let options = fluxolap_api::Options {
        cors: fluxolap_api::Cors::parse(&std::env::var("FLUXOLAP_CORS_ORIGINS").unwrap_or_default()),
        ui_dir: ui_dir(),
        examples_dirs: examples_dirs(),
        hosts: fluxolap_api::Hosts::parse(&std::env::var("FLUXOLAP_ALLOWED_HOSTS").unwrap_or_default(), &host),
    };
    if let fluxolap_api::Hosts::Only(names) = &options.hosts {
        tracing::info!("answering to localhost, IP addresses and the names {names:?} (FLUXOLAP_ALLOWED_HOSTS)");
    }
    if options.cors != fluxolap_api::Cors::Off {
        tracing::info!("CORS enabled for {:?}", options.cors);
    }
    if let Some(dir) = &options.ui_dir {
        tracing::info!("serving the web app in {} at /ui", dir.display());
    }
    let (stopping, stop) = tokio::sync::oneshot::channel();
    let signal = shutdown_signal(state.clone());
    let serve = axum::serve(listener, fluxolap_api::router_with(state.clone(), options)).with_graceful_shutdown(async move {
        signal.await;
        let _ = stopping.send(());
    });
    let too_late = async move {
        let _ = stop.await;
        tokio::time::sleep(shutdown_wait).await;
    };
    tokio::select! {
        result = serve.into_future() => result.expect("server error"),
        () = too_late => tracing::warn!("requests still open {} s after the stop: not waiting for them any longer", shutdown_wait.as_secs()),
    }

    let mut code = 0;
    if data_dir.is_some() {
        // Twice: a request still running may have written something during the first save. Without that, the second has nothing to do.
        match state.save_all().and_then(|()| state.save_all()) {
            Ok(()) => tracing::info!("saved state"),
            Err(e) => {
                tracing::error!("failed to save state: {e}");
                code = 1;
            }
        }
    }
    // Not by returning: that would wait for the threads of requests still running.
    std::process::exit(code)
}

#[cfg(test)]
mod tests {
    use super::{check_writable, listen_port, shutdown_wait};

    #[test]
    fn the_write_check_leaves_nothing_behind() {
        let dir = std::env::temp_dir().join(format!("fluxolap_write_check_{}", std::process::id()));
        assert!(check_writable(&dir).is_err(), "no such directory");
        std::fs::create_dir_all(&dir).unwrap();
        check_writable(&dir).unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_shutdown_wait_is_a_number_of_seconds() {
        assert_eq!(shutdown_wait(None).unwrap().as_secs(), 5);
        assert_eq!(shutdown_wait(Some(" 0 ")).unwrap().as_secs(), 0);
        assert!(shutdown_wait(Some("5s")).is_err());
    }

    #[test]
    fn a_port_that_is_none_is_an_error_not_the_default() {
        assert_eq!(listen_port(None), Ok(7777));
        assert_eq!(listen_port(Some("")), Ok(7777));
        assert_eq!(listen_port(Some(" 8080 ")), Ok(8080));
        assert!(listen_port(Some("80a")).is_err());
        assert!(listen_port(Some("70000")).is_err());
    }
}
