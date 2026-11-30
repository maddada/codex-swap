//! Unix multicall entry point for an optional user-owned `codex -> xswap` link.
use crate::{cli::Cli, fsutil, launch, store::Store};
use anyhow::{Context, Result, bail};
use clap::Parser;
use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    os::unix::{ffi::OsStrExt, fs::MetadataExt, process::CommandExt},
    path::{Path, PathBuf},
    process::Command,
};

pub(crate) fn invoked_as_codex() -> bool {
    env::args_os()
        .next()
        .is_some_and(|name| Path::new(&name).file_name() == Some(OsStr::new("codex")))
}

/// Follow PATH in order, retaining the vendor's original filename (which may
/// itself be an npm symlink). Skip every link or hardlink to this executable.
pub(crate) fn resolve_binary(binary: &OsStr) -> Result<PathBuf> {
    #[cfg(target_os = "linux")]
    let this = fs::metadata("/proc/self/exe")?;
    #[cfg(not(target_os = "linux"))]
    let this = fs::metadata(env::current_exe()?)?;
    let usable = |path: &Path| {
        path.metadata().is_ok_and(|m| {
            m.is_file() && m.mode() & 0o111 != 0 && (m.dev(), m.ino()) != (this.dev(), this.ino())
        }) && path
            .canonicalize()
            .is_ok_and(|target| target.file_name() != Some(OsStr::new("xswap")))
    };
    if binary.as_bytes().contains(&b'/') {
        let candidate = std::path::absolute(Path::new(binary))?;
        if usable(&candidate) {
            return Ok(candidate);
        }
        bail!(
            "configured Codex binary is unavailable or points to xswap; set XSWAP_CODEX_BIN to the official CLI"
        );
    }
    let path =
        env::var_os("PATH").context("PATH is missing; set XSWAP_CODEX_BIN to the official CLI")?;
    env::split_paths(&path)
        .map(|dir| dir.join(binary))
        .find(|candidate| usable(candidate))
        .map(std::path::absolute)
        .transpose()?
        .context("could not find the official Codex CLI on PATH; install it or set XSWAP_CODEX_BIN")
}

fn native(binary: &OsStr, args: &[OsString]) -> Result<()> {
    let program = resolve_binary(binary)?;
    // An externally configured script can itself exec 'codex'. A PID survives
    // exec, but a new terminal or a child Codex invocation gets a new PID.
    Err(Command::new(program)
        .args(args)
        .env("XSWAP_NATIVE_EXEC_PID", std::process::id().to_string())
        .exec())
    .context("could not execute the official Codex CLI")
}

pub(crate) fn run() -> Result<()> {
    if env::var("XSWAP_NATIVE_EXEC_PID")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        == Some(std::process::id())
    {
        bail!(
            "the configured launcher executed xswap again; set XSWAP_CODEX_BIN to the official Codex CLI"
        );
    }
    // Linux's process guard recognizes native clients by comm. Before taking
    // the registry lock or becoming a terminal supervisor, identify this
    // launcher correctly even when the kernel started it through the link.
    #[cfg(target_os = "linux")]
    if unsafe { libc::prctl(libc::PR_SET_NAME, c"xswap".as_ptr(), 0, 0, 0) } != 0 {
        return Err(std::io::Error::last_os_error()).context("identify the xswap launcher");
    }
    let args: Vec<_> = env::args_os().skip(1).collect();
    let binary = env::var_os("XSWAP_CODEX_BIN").unwrap_or_else(|| "codex".into());
    if !crate::config_assets::local_tui(&args)
        || [
            "CODEX_HOME",
            "CODEX_SQLITE_HOME",
            "OPENAI_API_KEY",
            "CODEX_API_KEY",
            "CODEX_ACCESS_TOKEN",
            "OPENAI_ACCESS_TOKEN",
        ]
        .iter()
        .any(|key| env::var_os(key).is_some_and(|value| !value.is_empty()))
    {
        return native(&binary, &args);
    }
    let cli = Cli::try_parse_from(["xswap", "run"])?;
    let root = match &cli.data_dir {
        Some(root) => root.clone(),
        None => fsutil::default_data_dir(&fsutil::user_home()?)?,
    };
    if !root.join("accounts.json").try_exists()? {
        return native(&binary, &args);
    }
    let store = Store::open(&cli)?;
    if store.data.accounts.is_empty() {
        let program = store.codex_bin(&cli);
        drop(store);
        return native(&program, &args);
    }
    launch::run_in_store(&cli, store, None, launch::Mode::Launcher, &args)
}
