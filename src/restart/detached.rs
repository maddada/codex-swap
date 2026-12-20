//! A session leader without a foreground supervisor needs a new PTY. Pass
//! each project's supported settings directly to its own checked tmux child.
//! A shared server, an argument file and the process list must not carry them.
use super::{in_place::Channel, terminals::Terminals};
use crate::cli::{Action, Cli};
use anyhow::{Context, Result, ensure};
use clap::Parser;
use serde::{Deserialize, Serialize};
use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{BufReader, Read, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        process::CommandExt,
    },
    path::Path,
    process::Command,
    time::Duration,
};

// No original launch process remains to inherit from in this case. Never
// transplant a raw Codex environment, shell startup code or account tokens.
fn supported(key: &[u8]) -> bool {
    let Ok(name) = std::str::from_utf8(key) else {
        return false;
    };
    const SETTINGS: &[&str] = &[
        "XSWAP_HOME",
        "XSWAP_CODEX_HOME",
        "XSWAP_CODEX_BIN",
        "XSWAP_STOP_CODEX",
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "PATH",
        "LANG",
        "LANGUAGE",
        "TZ",
        "TMPDIR",
        "TMP",
        "TEMP",
        "EDITOR",
        "VISUAL",
        "PAGER",
        "COLORTERM",
        "NO_COLOR",
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "SSH_AUTH_SOCK",
        "XAUTHORITY",
        "DBUS_SESSION_BUS_ADDRESS",
        "XDG_RUNTIME_DIR",
        "XDG_CONFIG_HOME",
        "XDG_CACHE_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_DATA_DIRS",
        "VIRTUAL_ENV",
        "VIRTUAL_ENV_PROMPT",
        "CONDA_PREFIX",
        "CONDA_DEFAULT_ENV",
        "CONDA_SHLVL",
        "CONDA_EXE",
        "CONDA_PYTHON_EXE",
        "CONDA_PROMPT_MODIFIER",
        "MAMBA_ROOT_PREFIX",
        "MAMBA_EXE",
        "PYTHONHOME",
        "PYTHONPATH",
        "PYTHONNOUSERSITE",
        "PYTHONUNBUFFERED",
        "PYENV_ROOT",
        "PYENV_VERSION",
        "UV_PROJECT_ENVIRONMENT",
        "UV_PYTHON",
        "UV_CACHE_DIR",
        "UV_PYTHON_INSTALL_DIR",
        "GOPATH",
        "GOROOT",
        "CARGO_HOME",
        "RUSTUP_HOME",
        "RUSTUP_TOOLCHAIN",
        "JAVA_HOME",
        "NODE_PATH",
        "NVM_BIN",
        "NVM_DIR",
        "PNPM_HOME",
        "BUN_INSTALL",
        "GEM_HOME",
        "GEM_PATH",
        "LD_LIBRARY_PATH",
        "LIBRARY_PATH",
        "CMAKE_PREFIX_PATH",
        "CPATH",
        "PKG_CONFIG_PATH",
        "CUDA_HOME",
        "CUDA_PATH",
        "CUDA_VISIBLE_DEVICES",
        "NVIDIA_VISIBLE_DEVICES",
        "HF_HOME",
        "HF_HUB_CACHE",
        "TORCH_HOME",
        "WANDB_DIR",
        "WANDB_PROJECT",
        "WANDB_ENTITY",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "no_proxy",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "REQUESTS_CA_BUNDLE",
        "CURL_CA_BUNDLE",
        "NODE_EXTRA_CA_CERTS",
    ];
    SETTINGS.contains(&name)
        || name
            .strip_prefix("CONDA_PREFIX_")
            .is_some_and(|n| n.parse::<u32>().is_ok())
        || matches!(
            name,
            "LC_ALL"
                | "LC_CTYPE"
                | "LC_COLLATE"
                | "LC_TIME"
                | "LC_MESSAGES"
                | "LC_MONETARY"
                | "LC_NUMERIC"
                | "LC_PAPER"
                | "LC_NAME"
                | "LC_ADDRESS"
                | "LC_TELEPHONE"
                | "LC_MEASUREMENT"
                | "LC_IDENTIFICATION"
        )
}

fn project_environment(env: &[u8]) -> Vec<Vec<u8>> {
    env.split(|b| *b == 0)
        .filter_map(|item| {
            let pos = item.iter().position(|b| *b == b'=')?;
            supported(&item[..pos]).then(|| item.to_owned())
        })
        .collect()
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    environment: Vec<Vec<u8>>,
    args: Vec<Vec<u8>>,
}

pub(super) struct Window {
    pub index: usize,
    channel: Channel,
    payload: Payload,
}

impl Window {
    pub(super) fn reserve(index: usize, pid: u32) -> Result<Self> {
        let env = fs::read(format!("/proc/{pid}/environ"))?;
        let environment = project_environment(&env);
        ensure!(
            environment.iter().any(|pair| pair.starts_with(b"HOME=/")),
            "a detached session needs an absolute original HOME"
        );
        Ok(Self {
            index,
            channel: Channel::new()?,
            payload: Payload {
                environment,
                args: Vec::new(),
            },
        })
    }

    pub(super) fn matches_environment(&self, env: &[u8]) -> bool {
        let mut expected = self.payload.environment.iter().collect::<Vec<_>>();
        let actual = project_environment(env);
        let mut current = actual.iter().collect::<Vec<_>>();
        expected.sort_unstable();
        current.sort_unstable();
        expected == current
    }

    pub(super) fn stage(&mut self, args: &[OsString]) -> [OsString; 2] {
        self.payload.args = args.iter().map(|s| s.as_bytes().to_owned()).collect();
        [
            "resume-detached".into(),
            self.channel.directory().as_os_str().to_owned(),
        ]
    }

    pub(super) fn send(&self, terms: &Terminals) -> Result<()> {
        let mut stream = self.channel.accept(terms.pane_pid(self.index)?)?;
        stream.write_all(&serde_json::to_vec(&self.payload)?)?;
        Ok(())
    }
}

pub(crate) fn resume(directory: &Path) -> Result<()> {
    let stream = Channel::connect(directory)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let payload: Payload = serde_json::from_reader(BufReader::new(stream.take(16 * 1024 * 1024)))?;
    let args = payload
        .args
        .into_iter()
        .map(OsString::from_vec)
        .collect::<Vec<_>>();
    let cli = Cli::try_parse_from(
        std::iter::once(OsStr::new("xswap")).chain(args.iter().map(OsString::as_os_str)),
    )?;
    ensure!(
        matches!(cli.command, Action::ResumeSwitched { .. }),
        "unexpected tmux launch"
    );
    // Restore the source HOME before opening the registry. Preserve only
    // the fresh PTY's own terminal identity from tmux.
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.env_clear().arg0("xswap").args(args);
    for key in [
        "TERM",
        "TERM_PROGRAM",
        "TERM_PROGRAM_VERSION",
        "TMUX",
        "TMUX_PANE",
    ] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd.env("XSWAP_RESUMED_PANE", "1")
        .env("PWD", std::env::current_dir()?);
    for item in payload.environment {
        let pos = item
            .iter()
            .position(|b| *b == b'=')
            .context("invalid project environment")?;
        ensure!(supported(&item[..pos]), "unexpected project setting");
        cmd.env(
            OsStr::from_bytes(&item[..pos]),
            OsStr::from_bytes(&item[pos + 1..]),
        );
    }
    Err(cmd.exec()).context("launch xswap with the original project settings")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn settings_are_literal_and_exclude_credentials_and_terminal_metadata() {
        let env = b"PATH=/project\0CONDA_PREFIX_2=/base\0OTHER_KEY=not-for-tmux\0XSWAP_RESUMED_PANE=1\0HERDR_PANE_ID=wrong\0CODEX_HOME=old\0CODEX_ACCESS_TOKEN=secret\0OPENAI_API_KEY=secret\0LD_PRELOAD=bad\0HTTP_PROXY=https://a:b@host?a=b\0PYTHONPATH=\xff\0";
        let keys = project_environment(env);
        assert_eq!(
            keys,
            [
                b"PATH=/project".as_slice(),
                b"CONDA_PREFIX_2=/base",
                b"HTTP_PROXY=https://a:b@host?a=b",
                b"PYTHONPATH=\xff"
            ]
        );
    }
}
