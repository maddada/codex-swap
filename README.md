# codex-swap (`xswap`)

A CLI for running Codex under different ChatGPT accounts, with usage reporting, directory mappings, portable account backups and optional shared conversation history. Inspired by the `cswap run` workflow from [claude-swap](https://github.com/realiti4/claude-swap), using the permanent account-directory approach from [swapdex](https://github.com/youdie006/swapdex).

Save your current Codex login with `xswap add`, then use `xswap switch` to change the login used by a plain `codex` command. Saved accounts have private credential snapshots. The globally active account normally uses the main Codex home. If both copies have valid refresh times and the saved login for that same owner is newer, xswap uses the newer copy. Codex owns token refresh.

## Install

Supports macOS 11 or newer, Linux, WSL and native Windows on ARM64 and x86-64. Install the official Codex CLI separately and make sure `codex` is on PATH.

### macOS and Linux (install script)

Install or upgrade the native executable with one command, without Homebrew, Rust or administrator access:

```sh
curl -fsSL https://github.com/maddada/codex-swap/releases/latest/download/install.sh | sh
```

The script selects the build for your computer (native Apple Silicon even from a Rosetta shell; static musl on Linux), verifies the archive against the release’s SHA-256 checksums and checks `xswap --version` before installing `xswap` to `~/.local/bin`. `LICENSE` and `THIRD_PARTY_NOTICES.md` go to `~/.local/share/doc/codex-swap` (or `$XDG_DATA_HOME/doc/codex-swap`). It uses `curl` or `wget`, needs no terminal input and never edits shell profiles; it prints a note when the directory is not on PATH. Set `XSWAP_VERSION=0.3.4` for a specific release or `XSWAP_INSTALL_DIR=/path/to/bin` for another directory.

The script writes `.xswap-install-receipt.json` beside the executable, recording the method, directory, version and the executable’s SHA-256. `xswap upgrade` reruns the same installer for that directory when the receipt matches the running executable.

### Homebrew (recommended)

Run this command to install on macOS and linux (requires homebrew to be installed)

```sh
brew tap maddada/tap && brew trust --formula maddada/tap/codex-swap && brew install maddada/tap/codex-swap
```

This command adds the tap, marks it as trusted, then installs codex-swap.

Homebrew installs a prebuilt `xswap` executable, with `LICENSE` and `THIRD_PARTY_NOTICES.md` in its documentation directory. Rust and Cargo are not required. Linux releases are statically linked with musl, so they do not depend on a particular glibc version.

To update:

```sh
xswap upgrade
```

For Homebrew installations on macOS and Linux this runs `brew upgrade maddada/tap/codex-swap`; install-script installations rerun the install script for the same directory. `xswap update` and `xswap --upgrade` are also accepted, matching cswap.

### Windows (PowerShell)

Install or upgrade the native executable with one command:

```powershell
irm https://github.com/maddada/codex-swap/releases/latest/download/install.ps1 | iex
```

The installer selects x64 or ARM64, verifies the archive against the release’s SHA-256 checksums and installs the executable, `LICENSE` and `THIRD_PARTY_NOTICES.md` to `%LOCALAPPDATA%\Programs\codex-swap`, adding it to your user PATH. Upgrades replace the executable and notices together, restoring the previous files if replacement fails. No Cargo or administrator access is needed for installation. Open a new terminal afterward. `xswap upgrade` runs the installer for the current executable’s directory and preserves your PATH settings. Automatic cleanup recognises retired installs by their installation marker and file list. Unmarked backups from older releases are retained.

Managed accounts share configuration through symbolic links. Enable **Windows Developer Mode** (or grant your account the Create symbolic links privilege) before creating or importing managed accounts or enabling shared history. Existing adopted homes can run without shared links. npm’s `codex.cmd` launcher is supported. Windows batch launchers use Rust’s batch-file handling through `cmd.exe`, which can reject special-character or multiline arguments. Use a native `codex.exe` via `--codex-bin` for those prompts.

For an explicit version or installation directory, download the script and run it locally:

```powershell
Invoke-WebRequest https://github.com/maddada/codex-swap/releases/latest/download/install.ps1 -OutFile install.ps1
.\install.ps1 -Version v0.3.1 -InstallDir "$env:LOCALAPPDATA\Programs\codex-swap"
```

Use `-NoPathUpdate` to manage PATH yourself. The installer also upgrades existing installations; a running old executable is retired and cleaned up by a later installer run after it exits.

### Download a binary

Download the archive for your computer and `SHA256SUMS` from [GitHub Releases](https://github.com/maddada/codex-swap/releases/latest):

| Computer | Archive target |
| --- | --- |
| macOS Apple Silicon | `aarch64-apple-darwin` |
| macOS Intel | `x86_64-apple-darwin` |
| Linux / WSL ARM64 | `aarch64-unknown-linux-musl` |
| Linux / WSL x86-64 | `x86_64-unknown-linux-musl` |
| Windows ARM64 | `aarch64-pc-windows-msvc` |
| Windows x64 | `x86_64-pc-windows-msvc` |

Verify the downloaded archive against its entry in `SHA256SUMS` using `shasum -a 256` on macOS, `sha256sum` on Linux or `Get-FileHash -Algorithm SHA256` in PowerShell. Unix archives contain `xswap`; Windows ZIP archives contain `xswap.exe`. Extract the executable into a directory on PATH and retain the accompanying `LICENSE` and `THIRD_PARTY_NOTICES.md`. Any product embedding or redistributing the executable must include these documents. No compiler is needed.

### Build from source

Developers building from source need Rust 1.85 or newer:

```sh
cargo install --git https://github.com/maddada/codex-swap --locked
xswap --version
```

From a checkout:

```sh
cargo install --path . --locked
```

Cargo installs the `xswap` executable into `~/.cargo/bin`. To use `~/.local/bin` instead, add `--root ~/.local` to the install command.

On macOS and Linux, `xswap upgrade` first recognises install-script installations by their receipt, then detects Cargo installations and runs `cargo install --git https://github.com/maddada/codex-swap --locked --force --root <original-root>`, including for installations originally built with `--path`. Detection follows executable symlinks and preserves custom install roots. Homebrew installations use Homebrew without requiring Cargo. An unrecognized Unix installation prints manual upgrade instructions and exits with status 1; a missing package manager also exits with status 1. Package-manager output and exit status are preserved, and upgrading does not initialize accounts or launch Codex.

## Set up accounts

Close existing Codex sessions. Sign into the first account using Codex, then save it after the login command exits:

```sh
codex login
xswap add --alias personal
```

Before signing into another account, save the current account again to capture any credentials Codex refreshed. Then register the new login:

```sh
xswap add
codex login
xswap add --alias work
xswap list
```

`add` snapshots the current file-based ChatGPT credentials into a private managed account home. Changing the normal Codex login afterward does not overwrite the saved account. Saving an already registered identity refreshes that account’s saved credentials rather than creating a duplicate slot. Existing aliases and directory mappings stay attached to the account. After reauthentication, run `xswap add` again to save the replacement credentials. A direct `codex login` replaces the previous main-home login; xswap cannot recover refreshed credentials that were overwritten before they were saved.

The original account means the first saved account from the main Codex home. `xswap switch default` restores it. Existing 0.2 registries preserve their original account’s slot and alias when moving its credentials from an adopted main home into a managed snapshot.

As a convenience, xswap can also open Codex’s sign-in flow directly in a new account home:

```sh
xswap add --login --alias secondary --share-history
# On a headless computer:
xswap add --login --alias another --share-history --device-auth
```

Enter the new account’s email when prompted, or pass `--email user@example.com`, then choose that account in the browser. xswap verifies the returned email and rejects accounts already registered. Pass `--any-account` instead to skip the email and save whichever account the browser signs in to; an account that is already registered is still rejected. The slot is saved only after login succeeds; cancellation or a mismatched email leaves saved accounts unchanged.

To reconnect an existing account:

```sh
xswap login 2
```

You can choose an explicit slot or register a login from another Codex home:

```sh
xswap add --slot 5 --alias another
xswap add --home ~/.codex-profiles/work --alias work
```

Email selection is case-insensitive. If the same email belongs to multiple workspaces, select a slot number or unique alias.

Aliases are 1-64 ASCII letters, digits, dots, hyphens or underscores. They cannot start with a hyphen, be a number or be `default`; aliases are unique regardless of case. To repair an older alias beginning with a hyphen, use its slot number: `xswap rename 2 work-team`.

## Interactive account dashboard

Run `xswap tui` in a terminal. The dashboard opens only with this command, so plain `xswap` and scripted calls never start it. Each account shows its slot, email, alias and status on one line when space permits. **Reset vouchers** is the number of manual resets available to that account. Beside each quota bar, **Quota refills in** shows the time until that allowance recovers automatically, followed by the scheduled Pacific time (PST/PDT). A question mark means the service did not report the value. The live countdown updates locally. Saved snapshots show the time remaining when each account was read. Choose **Switch account** to open the full-screen account picker. Click any line of the account’s block, or use the arrow keys and **Enter**. After picking the account, choose **New launches only** to set the launch default for future sessions. On Linux, **Switch running sessions too** also changes the main login and offers to restart saved sessions on that account. The scope picker starts on **Cancel**. The dot marks the launch default. When both roles match, the dashboard shows **● main + default**. The menu and Watch view check for local account changes about once a second. **Esc** returns one screen. **Run Codex** opens the same kind of picker for a single launch. [Switch account preview](docs/dashboard-switch.png)

On Linux, choose **Run restartable Codex** to start a session with shared conversation history. When you want to move saved sessions to another account, open **Switch account** in a separate terminal and confirm the sessions shown. Click **[I] Details** or press **I** on the dashboard to read and copy the full result, including recovery or attach commands.

Open **Watch accounts** for a full-screen view of remaining quota, model-specific windows, reset times and individual errors. Use the arrow keys or click an account to highlight its readings. **PgUp/PgDn** scrolls through long accounts. The dashboard reads quotas once on open. Press **R** to reload the registry and fetch fresh usage, or **Esc** to go back. Both shortcuts are also clickable in the footer. Under **Theme**, choose **Graphite** or **Tide** for this visit. [Watch screen preview](docs/dashboard-watch.png)

**Reset…** shows each account’s banked reset count and earliest known credit expiry. Select an account to see individual expirations in Pacific time, countdowns, natural quota recovery and a preview of what the current rules would do. **Choose a reset credit…** lets you review and confirm a single redemption. The service can return only a count or a partial list. A saved usage snapshot opens a read-only view.

**Automatic reset settings…** applies to one account. The default is **Off**. Choose **Notify only** to see decisions or **Auto-redeem** to allow spending. The default low-quota rule waits until a supported main allowance has **1% or less** remaining. Select **0%** to wait for exhaustion. The optional expiry rule watches the last hour of a credit’s life and uses the same quota threshold. With 7% left, an expiring credit can trigger a reminder. Automatic redemption also waits when the depleted allowance naturally recovers within 30 minutes. Eligible actions use one available credit, preferring the earliest known expiry.

Start the monitor explicitly with **Start monitor here…** to watch configured accounts while that account page is open. For monitoring across TUI visits, run `xswap reset watch` in a separate terminal and stop it with **Ctrl-C**. Use `xswap reset watch --once` for a single pass. Manual and automatic redemptions both use the saved account’s login and keep its current Codex sessions running.

**Monitor activity…** shows decisions and errors across the configured accounts. A credit entering its final hour can generate a reminder even when the monitor is waiting for natural recovery. If a redemption response is lost, the next eligible attempt reuses the original credit and request ID. After a confirmed redemption the monitor waits for evidence that quota recovered before using another credit. A temporary registry lock is retried in continuous mode. A one-shot check reports failure if a service error prevents it from evaluating an enabled rule.

**Add account** can save the current main-home login or open Codex’s sign-in flow. Saving the main login also makes its slot the launch default, as with `xswap add`. **Disable / enable account** changes eligibility for implicit launches. **Remove account** asks for confirmation, forgets the registration and its directory mappings, and retains the credential and history files in that account’s home. After these actions, the menu shows the result and reloads the account list.

```sh
python3 scripts/demo_workflows.py --ui        # isolated Linux/macOS demo with synthetic quotas
xswap tui --from-json "$HOME/xswap-usage.json"       # display saved quotas for matching registered owners
```

![Account dashboard showing sample quota windows and account actions](docs/dashboard.png)

With `--from-json`, refresh rereads the file. Account actions still use the selected registry. The demo supplies its own registry, credentials and Codex executable.

## Run, resume and fork

```sh
xswap run personal --share-history
xswap run work --share-history
xswap run 2 --share-history -- resume SESSION_ID
xswap run work --share-history -- fork SESSION_ID
xswap run user@example.com --share-history -- --model MODEL "Your prompt"
```

Use `xswap run --pick` to choose an enabled saved account by slot for a single launch. For example, `xswap run --pick --share-history -- resume SESSION_ID` passes the specified conversation to Codex. The picker uses the local registry, overrides directory mappings for this run and leaves the global login and saved launch default in place. It requires terminal input and stderr. Press Enter on an empty line or Ctrl-C to cancel. Scripts can pass a slot or alias directly.

Everything after `--` is passed as individual arguments to Codex. Unix and native Windows `.exe` launches do not use a shell; Windows `.cmd`/`.bat` launchers have the batch-file limitations described above. xswap preserves the working directory, terminal and Codex exit status. On Windows, Codex and its descendants are tied to the launcher’s lifetime: closing or killing xswap ends that spawned process tree. It does not add permission-bypass flags. If you want those, put them in your own wrappers:

```sh
x1() { xswap run personal --share-history -- --yolo "$@"; }
xw() { xswap run work --share-history -- --yolo "$@"; }
xr() { x1 resume "$@"; }
xf() { x1 fork "$@"; }
```

Account selection removes inherited `OPENAI_API_KEY`, `CODEX_API_KEY`, `CODEX_ACCESS_TOKEN` and `OPENAI_ACCESS_TOKEN` from the child environment. Registered accounts use Codex's file credential backend. Overrides of that backend, or of `sqlite_home` while sharing history, are rejected rather than silently changing the selected account or conversation store. Other Codex arguments are forwarded unchanged.

## Switch the global Codex login

In the dashboard, **Switch account → New launches only** updates the account that future `xswap run` sessions use. Existing sessions keep their login. To apply this choice to interactive `codex` launches on Unix, put an optional user-level link to xswap ahead of the official Codex executable on PATH. For an xswap installation in `~/.local/bin`, run:

```sh
ln -s xswap "$HOME/.local/bin/codex"
```

This command requires an available filename and leaves any existing entry intact. A new shell will pick up the link. Plain `codex` then uses the same directory mappings and launch default as `xswap run`. The launcher starts local interactive sessions with `--no-daemon` to keep each account separate from existing background sessions. This requires an official Codex CLI that supports that flag. Explicit Codex homes and authentication environments, native services and commands such as `codex login` and `codex exec` go directly to the official CLI. To undo the opt-in, remove the link you created.

Switch the global login from a separate terminal:

```sh
xswap switch work
codex                         # now uses work
xswap switch personal
xswap switch                  # next complete, enabled account
xswap switch default           # restore the original saved account
xswap --status --json          # cswap-compatible spelling
xswap --switch-to 1            # cswap-compatible spelling
```

`switch` saves the latest outgoing main-home credentials before restoring the selected account into the main home’s regular `auth.json`. It also sets the saved default for future `xswap run` launches. When the saved login for the same owner has a newer last_refresh, switching preserves it and switching back restores it. Otherwise the main login takes precedence. The command does not create an auth symlink or refresh tokens itself.

Existing Codex processes cache authentication. Before replacing the global login, xswap checks for all running Codex processes owned by your user, including independent launches and other account homes. On Linux an interactive switch offers to restart eligible sessions. To close all blocking Codex processes without resuming them, pass `--stop-codex`. This option skips the interactive prompt. Keep new Codex launches closed until the switch finishes, since external programs do not share xswap’s registry lock.

### Move individual sessions on Linux

Open **Switch account**, choose the destination, then **Move a session...**. Pick a verified terminal and review its UUID and project before choosing **Restart & resume**. The other sessions, main login and launch default stay unchanged. The destination must already use shared history. The equivalent CLI accepts repeated `--pid` options.

```sh
xswap sessions
xswap sessions --to work --pid 1234 --pid 5678  # substitute verified Codex PIDs
```

Use a separate terminal. A move interrupts the selected turns and reopens each saved conversation at the destination shown by `xswap sessions`. Unsent input and active tools cannot be restored. Inaccessible processes and unverified writers are listed separately. If a supervised client closes its SQLite handles while idle, xswap checks its shared state index in read-only mode. The active CLI record must match the locked conversation, project and open log. Missing or ambiguous records block the move. Only a uniquely identified CLI thread may resume. A matching internal guardian is recognized by its source, parent, session ID and writer lock. Its own work is not replayed.

A full restart requires every session to qualify. With `--restart-sessions`, a failed preflight leaves the processes running. A plain interactive `switch` can still ask to end all running sessions. The explicit `--stop-codex` option closes processes without resuming them. When a handoff fails after stopping a session, xswap attempts to restore its original account in the original terminal or reserved recovery window if the login, shared history and writer are still verifiable. It never replaces a live pane. Check the private recovery file for per-session progress and use the printed recovery instructions if necessary. After a global login has committed, restoring one failed writer leaves the new global login and successful writers in place.

### Restart the verified sessions under the new login (Linux)

In the dashboard, select **Run restartable Codex...** and pick the account for each project terminal. This enables conversation-history sharing with the main Codex home for that account. The CLI equivalents are:

```sh
# In each project terminal:
xswap run personal --restartable
# From a separate terminal, once your sessions have saved conversations:
xswap switch work --restart-sessions
```

An ordinary interactive switch, including the dashboard’s **Switch account** action, also offers a restart when all sessions qualify. When some sessions do not qualify, `xswap switch` asks to end Codex as it always did; `--restart-sessions` reports the blocking sessions instead. The prompt lists process IDs, conversation UUIDs and working directories. Finish any active command and save work before confirming. A restart interrupts the current turn and opens each saved conversation at its last persisted point. Running tools and unsent messages must be handled in the resumed session.

Restart requires Linux and an interactive Codex session with a saved thread in the shared history. Use `--restartable` to opt an account into shared history. For accounts already using shared history, xswap supervises plain interactive launches and `resume UUID` through both `xswap run` and the optional `codex` launcher. These sessions run with `--no-daemon`. Dedicated terminal session leaders can also qualify. Before stopping the group, xswap verifies each process’s terminal, session writer lock, open transcript and shared state. Background services, private histories, unsupported launch options and unsaved threads can block the restart. If a process cannot be verified, the dashboard lists the blocking PIDs, their terminals when available, and the reasons. Choose **Back** to finish those sessions and retry, or **New launches only** to apply the selected account to future sessions while the group keeps running. `XSWAP_STOP_CODEX=never` also refuses a restart while Codex is running.

macOS and Windows retain the existing process guard and manual resume flow.

#### Where each conversation resumes

The final column of `xswap sessions` and the confirmation dialog show the recovery destination for each PID.

- **Original terminal** retains the same PTY, foreground job, working directory and launch environment. The supervisor uses that project's original Codex entry point, even when the switch runs from a different npm installation, Python environment or shell. A user-created tmux pane stays in its existing session. A fresh supervised launch has no tmux dependency.
- **Original Herdr pane** also keeps the original Herdr workspace, tab and pane. After matching the resumed writer to the pane's foreground PID, xswap reports the UUID through Herdr's local session API. Herdr determines busy and idle status.
- **Earlier supervisors** may need tmux with `detach-client -E` for the first move. For an older private xswap window, xswap can return control to a uniquely verified original client. Detach additional viewers first.
- **tmux, supported settings only** applies to eligible standalone terminal leaders without a supervisor and private recovery windows without an original client. These use a private tmux window and the printed attach command. A per-window local connection transfers [supported project settings](src/restart/detached.rs) such as PATH, virtual environments, Conda, toolchain paths, CUDA visibility, locale, proxy settings and SSH agent sockets. Project-specific variables outside this list require a supervised launch. The switching shell's environment stays out of the private server.

The Codex PID changes on each restart. The UUID stays the same. xswap sets the selected account home and shared SQLite location, and removes shell authentication overrides. It checks the entry point before stopping Codex and compares the resumed environment in memory. For older launches with no recorded wrapper, it checks explicit overrides and the original npm package or native image. An unavailable executable blocks the move. A tracking or environment warning after writer verification leaves that writer running. It is safe to inspect the warning without launching another copy of the thread.

Launches predating the supervisor protocol need one manual restart to opt in. Before stopping the first process, xswap prints a private recovery file containing the session IDs and directories. If a move fails, run `xswap status` and `xswap sessions`. For a conversation with no live writer, open its saved project and run `xswap run ACCOUNT --restartable -- resume UUID` with the intended account and recorded UUID.

On Windows, the Codex desktop app must also exit completely before a global switch. Recent Microsoft Store builds run as `ChatGPT.exe` inside the `OpenAI.Codex` package; xswap checks that package path to distinguish Codex from the separate ChatGPT app. Run the switch from an external PowerShell window, then reopen Codex desktop and start new CLI sessions:

```powershell
xswap switch 2
codex login status
```

`xswap run 2` selects account 2 only for that CLI launch; it does not change the desktop account. `list` showing `present` means that local credentials exist, not that the server accepts them. Check a saved account with `xswap usage 2`. If its credentials are rejected, reconnect that account with `xswap login 2`, complete the browser sign-in for the matching email, and retry. Avoid `codex logout` when switching: use the saved accounts instead.

If Windows denies process inspection, xswap reports the blocking PID and leaves the global login unchanged. Close that process, or run the external PowerShell window with the same privileges as that process. This can happen when an elevated terminal is open alongside a normal terminal.

`status` reports the identity currently installed in the main Codex home; `launchDefault` separately reports the saved choice for `xswap run`. Signing into another account directly with `codex login` can change the global login without changing that saved choice. Run `xswap add` to save the new login, or `xswap switch ACCOUNT` to restore a saved account.

Explicit `xswap run work` and directory mappings select an account for that launch without switching the global login. An explicit `xswap run default` selects the saved original account, even when a different account is globally active.

An invalid, incomplete or unsupported login in the main Codex home does not block listing, launching, reconnecting or exporting an account with a separate saved home. xswap reports a main-login diagnostic on stderr and uses the selected account's own credentials unless a valid main identity positively matches it. `status` still reports main-home errors, and global switching refuses to replace an unrecognized main login. Entries whose saved home is the main home still report errors from that source. Home aliases resolve to their physical destinations so leases and main-home replacement checks apply to the same directory.

## Directory mappings

```sh
xswap map work ~/projects/company
xswap map personal ~/projects/company/personal-tool
xswap map                          # list mappings
xswap run                          # choose the mapping for this directory
xswap unmap ~/projects/company/personal-tool
```

To see which home a launch would use from the current directory:

```sh
xswap resolve
xswap resolve work --json
```

`resolve` uses the same offline selection as `run`. The report separates the slot matching the global login (`globalAccount`) from the saved default slot (`launchDefault`), the mapping actually used (`mappedDirectory`), and the resulting `selectedAccount` and `codexHome`. A null global slot means xswap could not match the main login to a registration. A null selected account means Codex would use the main home directly. `source` is `explicit`, `directoryMapping`, `launchDefault`, `originalAccount`, or `mainHome`. Selection is a snapshot. At launch, xswap checks the credentials, leases, settings and history links again as needed.

A mapping applies to its directory and all subfolders. The nearest mapped ancestor wins. Paths are canonicalized, so a symlink to the same project uses the same mapping. Omit the directory in `map ACCOUNT` or `unmap` to use the current directory. `unmap` removes only the exact directory’s mapping; removing a nested mapping reveals its parent’s mapping again.

Selection order is an explicit `xswap run ACCOUNT`, then the nearest directory mapping, then the saved global default. `xswap run default` explicitly chooses the saved original account. `status` reports the installed main-home login; `switch` updates it and the saved launch default. Mapping `default` requires the original account to be saved first with `xswap add`.

Mappings stay attached to their account when you rename aliases or move/swap slots. Removing an account clears its mappings. If a mapped account is disabled, a bare launch fails with a clear message instead of choosing another account.

## Usage and pacing

```sh
xswap usage                        # saved global default
xswap usage work
xswap usage --all
xswap usage --all --compact          # one line per account, including each reported scope and reset
xswap usage --all --json
```

Usage reports each available Codex quota window’s percentage used and remaining, duration, reset timestamp and time until reset. It also includes additional model-specific or code-review windows and extra-use credits when the service reports them. The optional JSON field `usage.resetCreditsAvailable` gives the number of manual reset credits available to that account. A weekly window is identified by its reported duration even when Codex sends it in the primary slot.

In the compact view, the status comes from the account-wide `allowed` and `limitReached` flags. A model window can be exhausted while the account still reports `allowed`. Each window shows its scope, period, remaining percentage and reset timestamp. A question mark indicates a missing value. If Codex reports timing without a percentage, the window retains its timing and appears in the optional JSON array `usage.unmeasuredWindows`. Account errors stay on their own rows.

To inspect a previous reading offline, save the snapshot outside your checkout. On macOS or Linux, run `(umask 077; xswap usage --all --json > "$HOME/xswap-usage.json")`, then `xswap usage --compact --from-json "$HOME/xswap-usage.json"`. The snapshot view shows the fetch time of each row and preserves the recorded errors and exit status. From a source checkout, try `xswap usage --compact --from-json tests/fixtures/usage-v1.json` for a two-account example without any local logins.

Malformed optional model limits are skipped while healthy core and supplementary windows remain available. Console output shows a warning, and JSON includes `usage.warnings` when supplementary data was skipped. Warnings identify the field or entry number and validation failure without including response contents. A missing or null `additional_rate_limits` field produces no warning; malformed core quotas still fail the account report.

Pacing estimates end-of-window usage from the amount used and time elapsed. `ahead` means at least 10% projected quota remains; `on_track` means less than 10% remains; `behind` means the quota is projected to run out before reset. An exhaustion estimate appears only when it precedes reset. Pacing is unavailable for zero usage, a missing/expired reset window, or until at least 60 seconds and 1% of the window have elapsed. It is an estimate of a changing usage rate.

The API request and pacing follow [OpenUsage](https://github.com/robinebers/openusage). xswap reads the account’s current Codex access token and account ID to request `https://chatgpt.com/backend-api/wham/usage`. Codex still owns token refresh. If a token is expired, run Codex for that account to refresh it or use `xswap login ACCOUNT`. `list` and `status` remain local and make no usage requests. `--all` includes disabled accounts and reports account failures individually; it exits unsuccessfully if any report fails while preserving successful reports in the output.

## Manage accounts

```sh
xswap rename work company
xswap rename company --clear
xswap move 2 5                     # swaps if slot 5 is occupied
xswap swap 1 5
xswap disable 5
xswap enable 5
```

Renaming, enabling, disabling, moving and swapping work while that account's Codex sessions run. Aliases must be unique, ignoring case. Moving or swapping changes only slot numbers, preserving account homes, credentials, directory mappings and the account selected as global default. `disable` prevents implicit selection, rotation and choosing that account as a new mapping. An explicit switch or run can still select a disabled account. It does not erase credentials, stop running sessions or remove a saved default/mapping. Explicit commands such as `xswap run 5` still work; a disabled implicit choice produces an error until you enable it or explicitly select another account.

## Back up and migrate accounts

```sh
xswap export "$HOME/accounts-backup.json"
xswap export "$HOME/work-backup.json" --account work
xswap import "$HOME/accounts-backup.json"
xswap import "$HOME/accounts-backup.json" --remap-slots
```

**Backups contain plaintext login credentials.** xswap creates a new private JSON file and refuses to overwrite an existing file. Keep backups private and transfer them securely. The backup includes account credentials, aliases, slot numbers, enabled state, history-sharing preferences and the selected default. It excludes conversation history, configuration files, directory mappings and machine-local paths.

Import creates fresh managed account homes and validates all accounts before saving the registry. Imported shared settings/history use the destination computer’s main Codex home. Duplicate identities or aliases are refused. Occupied slots are refused unless `--remap-slots` is provided; remapping allocates free slots and prints the assignments. Failed validation leaves the saved registry unchanged and removes staged credentials. An import restores its backed-up launch default into an empty registry; an established registry keeps its existing launch default. Import does not change the installed global Codex login or redefine the destination’s original account. Use `xswap switch ACCOUNT` when you want to activate an imported account globally.

If saving the registry fails during import or `add --login`, xswap restores the previous registry before removing the new account homes. If that restoration also fails, xswap retains the new homes and reports their paths for recovery.

Export reads the latest main-home credentials for the globally active account and the saved home for inactive accounts. It works while that account's Codex sessions run. Imported credentials do not invalidate the original copy, but Codex’s refresh-token behavior still applies when using copies on multiple machines.

## What is shared

New managed homes share existing main-home settings and customizations: `config.toml`, named `*.config.toml` profiles, `AGENTS.md`, `AGENTS.override.md`, `skills`, `hooks`, `hooks.json`, `rules` and `agents`. These are symlinks, so edits are shared. Adopted homes keep their own configuration.

Managed launches also preserve relative `model_instructions_file`, `model_catalog_json`, `experimental_compact_prompt_file` and agent role `config_file` references from the main config and selected profile. Referenced files are linked within the account home; agent role directories are linked so nested references retain the role file's base. Put relative role files in a subdirectory such as `agents/`, or use an absolute path. Active references that require writing outside the managed home, root-level relative role files, account runtime paths and conflicting destination files are refused with guidance. Home references overridden by enabled project config or CLI settings are left to Codex's higher layer. Runtime aliases are checked against the account filesystem, including Codex's default `log` directory. Missing assets keep a link to their source; Codex decides whether the effective settings require them. Source settings remain editable through the existing shared config links.

Asset linking inspects user, selected-profile, project and CLI settings. If a system config, legacy managed config or macOS managed preference contains file paths, runtime locations, project-root markers or trust entries, relative user assets are conservatively refused because those controlled layers can change the projection. Use absolute file references in the shared config or launch Codex directly. xswap does not reproduce Codex's full managed-policy loader.

Help/version requests and `exec --ignore-user-config` skip user-asset inspection, as Codex does; arguments after the forwarded `--` remain literal. On case-insensitive filesystems, new links with non-ASCII relative path components, or non-ASCII runtime locations, are conservatively refused because native Unicode aliases can overlap private account state. Use absolute asset references for those paths. Safe Unicode asset paths remain supported on case-sensitive filesystems.

New login and reauthentication copy configs independently and resolve these file references against their original home. Native login can write its staging config without changing source settings, credentials or conversations. Adopted homes retain their own configuration base.

`--share-history` enables sharing with the main Codex home for:

| Item | Purpose |
| --- | --- |
| `sessions/` | Conversation transcripts and resume/fork |
| `archived_sessions/` | Archived transcripts |
| `session_index.jsonl` | Session names and lookup |
| `history.jsonl` | Prompt history |
| `thread-writer-locks/` | One active writer per conversation across accounts |
| SQLite state directory | Thread discovery and related persistent state |

The SQLite directory is selected through Codex's `sqlite_home` configuration, keeping databases and their WAL/SHM files together. If the main `config.toml` specifies `sqlite_home`, xswap uses it; otherwise it uses the main Codex home. Paths expand bare `~` and `~/...` against the user home (`~\...` is also supported on Windows, using its native profile directory); other relative paths resolve against the main Codex home. `.` and `..` are normalized without creating the destination. An inherited `CODEX_SQLITE_HOME` is not used as the sharing anchor. Account credentials, logs and account-local runtime state remain in their account home. An explicit opt-in is saved for that account even while its login uses the main home. If xswap detects shared history links left by a previously interrupted setup on an account marked private, run with `--share-history` to finish setup or `--no-share-history` to take the links out.

### Keep an account's history to itself again

```sh
xswap run work --no-share-history
```

This takes out the shared-history links in that account's home and nothing else, and remembers the choice for later launches. Conversations from before stay in the main home; new ones stay in the account's home. xswap refuses while Codex runs on that account, while the account is the main Codex login (its history is the main home's), and when the main `config.toml` sets `sqlite_home`, which every account reads.

```sh
xswap run work --share-history --merge-history
```

This turns sharing on again. `--share-history` alone is refused once the account has history of its own, so a launch command that always passes it never shows that history to the other accounts. With `--merge-history`, a managed account's own conversations and prompt history are added to the main home, and its own folders are set aside in the account home as `own-history-<time>`, so nothing is deleted. A conversation both homes have is continued when the account's copy goes on from the shared one; if the two went different ways, the main home keeps its own and the account's stays in the folder set aside.

Enable sharing when adding an account, before it creates private history. If an adopted or previously private home already contains history at these paths, xswap refuses to overwrite it. Preserve and merge that history explicitly before linking it, or keep that home private. Existing links must point to the chosen main home. xswap also refuses divergent config files or links rather than erasing them. If a Codex operation replaces a shared symlink with a real file, preserve/merge that file before the next shared launch; xswap detects the divergence.

Sharing means conversations are available to all the accounts you opt in. Resuming a conversation sends its context using the newly selected account. Sharing across Claude and Codex is not supported; this tool manages Codex only.

## Reauthenticate and remove

```sh
xswap login work
xswap login work --device-auth
xswap remove work
```

Reauthentication shows the expected saved account and opens a fresh Codex sign-in. Choosing the wrong browser account or cancelling leaves existing credentials unchanged. Retry the same `xswap login ACCOUNT` command and select the intended account; this also repairs a saved home left with another account’s credentials by an older version. A successful sign-in preserves the slot, alias and mappings.

Reauthentication works while Codex sessions on that account keep running: the new login replaces the same account's credentials, and running sessions pick it up the next time they refresh their token. Replacing a main-home login that belongs to a different account still requires existing Codex processes to be closed first. Removal also works while that account's sessions run, since it keeps the account's files. Other accounts remain available during login.

`remove` unregisters the account and prints its retained directory. It does **not** delete credentials or history, and does not log out Codex. Removing the selected launch default returns future launches to the saved original account when available. Removal does not rewrite the installed global login. Slot numbers are not automatically reused.

## Configuration and cleanup

```sh
xswap config
xswap config path
xswap config get codex-bin
xswap config set codex-bin /path/to/codex
xswap config set default-account work
xswap config unset codex-bin
xswap config unset default-account
```

The supported preferences are `codex-bin` (default `codex`) and `default-account` (default `default`, the saved original account). Preferences live in the registry shown by `config path`. `config set default-account ACCOUNT` performs the same global switch as `xswap switch ACCOUNT`, including its running-Codex guard. `config unset default-account` switches back to the saved original account. The preference stores a slot so renames and moves keep selecting the same account. `config get` and `config list` show the saved preference or its default. For launches/login, executable selection is `--codex-bin`, then `XSWAP_CODEX_BIN`, then the saved preference, then `codex` on PATH. A relative executable path saved by `config set` is resolved when you set it.

To erase xswap’s registry, preferences, mappings and managed account credentials/history:

```sh
xswap purge
# Noninteractive, explicitly confirm the deletion:
xswap purge --yes
```

`purge` requires typing `purge` at its interactive prompt or passing `--yes`. While Codex sessions or sign-ins still use an xswap account, purge names those processes and, in a terminal, offers to end them (`--stop-codex` ends them without asking). It deletes the managed `accounts/` tree, including homes retained by earlier `remove` commands, and abandoned sign-in staging created with the current xswap provenance marker. The marker binds staging to its filesystem directory identity; `login-*`/`new-login-*` names alone never authorize deletion. Unmarked legacy staging or unrelated folders with those prefixes stop purge before confirmation: inspect the reported directory and move it outside the data directory before retrying, or remove it manually only after confirming it is abandoned sign-in data.

Original and adopted Codex homes, and the targets of shared settings/history links, remain intact. Purge refuses if a cleanup directory overlaps an original/adopted home, or an account/sign-in has a live xswap lease. Staging must be owned real directories inside the private data root; links and invalid candidates cause an error. Sign-in staging stays leased through credential saving; interrupted launchers retain that lease in their Unix child, and Windows terminates the child with the launcher.

Purge confirms before stopping any process. It retires the managed account tree and registry together. Opening the registry restores an interrupted preparation. If physical deletion fails after the purge has committed, the error identifies the private directory still awaiting cleanup. Correct the reported filesystem error and retry purge.

Before deletion, staging is moved into a fresh private quarantine and its captured filesystem identity is verified there. A changed object or cleanup failure is retained at the reported quarantine path for manual recovery, and a remaining quarantine stops subsequent purge attempts. This narrows replacement races at the original staging path; advisory leases and private quarantine do not defend against hostile code running as the same OS user and mutating the quarantine itself.

Purge removes completed reset journals, the monitor’s last-check status and recognized restart recovery lists. Stop the reset monitor and let in-flight redemptions finish before purging. A journal for an unresolved redemption keeps the request ID needed if you register the same owner again. The completion report lists its path and any history files whose format could not be verified.

JSON includes `managedHomesRemoved`, `loginStagingHomesRemoved`, `historyFilesRemoved`, `retainedResetJournals` and `unrecognizedHistoryFiles`. Advisory lock files remain so concurrent processes keep using the same locks. Uninstall the executable separately through Homebrew or your installer directory.

## JSON interface for integrations

```sh
xswap list --json
xswap status --json
xswap switch work --json
xswap add --alias personal --json
xswap remove work --json
xswap map --json
xswap usage --all --json
xswap config get codex-bin --json
```

Successful JSON operations emit one object to stdout; login messages and diagnostics go to stderr. Account objects contain:

```json
{
  "number": 2,
  "alias": "work",
  "email": "user@example.com",
  "accountId": "account-id",
  "userId": "chatgpt-user-id",
  "plan": "pro",
  "home": "/path/to/effective/codex/home",
  "savedHome": "/path/to/saved/account/home",
  "managed": true,
  "enabled": true,
  "shareHistory": true,
  "isDefault": false,
  "isMainLogin": false,
  "isLaunchDefault": true,
  "loginStatus": "present"
}
```

The legacy `isDefault` field and the CLI star indicate the main login. Use `isMainLogin` and `isLaunchDefault` to distinguish the two roles. A disabled launch default blocks implicit launches until enabled or replaced. A directory mapping can override the launch default.

Every response has `schemaVersion: 1`. `list` contains `accounts`; `add` contains `account`; `status` and `switch` contain `active`, `defaultHome` and `usesOriginalDefault`; `remove` contains `removed` and `retainedHome`. `active` describes a saved account matching the actual main-home login, or is null when that login does not match a registered account. `launchDefault` reports the separately saved launch choice. Each account’s `home` is its effective credential/launch home. `savedHome` is its stored snapshot directory. Use `home` when reading current authentication or usage.

`loginStatus` is `present`, `login_required`, `invalid_credentials`, or `identity_changed`. `present` means structurally valid credentials exist locally; it does **not** promise that the server will accept the token or that quota remains. Identity fields can be null before login completes. Console and JSON status output omit tokens; `export` writes credentials only to the requested backup file. No command rotates tokens itself. Integrations must tolerate additional fields in future versions.

xswap follows Codex's authentication-mode precedence: explicit `chatgpt` permits stored credentials for other modes, but a missing/null mode with a non-null API key, personal access token, or Bedrock credential is rejected. Legacy ChatGPT files with missing/null mode and missing/null material for those other modes remain supported. `list` marks incompatible saved snapshots `invalid_credentials`. Incompatible main-home authentication makes `status` and `switch` return an authentication error. Use `xswap login <slot-or-alias>` to sign in with the registered ChatGPT identity. Credentials and account metadata stay in place until a verified login succeeds.

`usage` reads on demand. Add `--json --credit-expiry` to include the earliest reported expiry of an available reset credit. The optional reset monitor runs only when explicitly started. Account switching remains manual in xswap. A consuming application such as gxserver can switch a session by stopping it at an appropriate point and launching the chosen account with `resume` and the same session ID.

## Storage and authentication scope

On macOS/Linux, the registry defaults to `$XDG_DATA_HOME/codex-swap` when `XDG_DATA_HOME` is absolute, otherwise `~/.local/share/codex-swap`. On native Windows it defaults to `%LOCALAPPDATA%\codex-swap`. It contains `accounts.json`, permanent account directories, and advisory lock files. Registry writes are atomic. On Unix, registry/account directories use mode 0700 and registry/lock files use mode 0600; Windows uses owner-only ACLs. Codex writes its own `auth.json` credentials. Protect this runtime directory like your normal Codex home.

| Option / environment | Meaning |
| --- | --- |
| `--data-dir` / `XSWAP_HOME` | Separate xswap registry and managed homes |
| `--codex-home` / `XSWAP_CODEX_HOME` | Main Codex login, configuration and history home |
| `--codex-bin` / `XSWAP_CODEX_BIN` | Codex executable, default `codex` on PATH |

On first use, the main home defaults to `CODEX_HOME`, then `~/.codex` (`%USERPROFILE%\.codex` on Windows). It is persisted on the first registry mutation, so an inherited account-specific `CODEX_HOME` does not subsequently move the sharing anchor. A different explicit main home requires a different registry.

xswap manages **file-based ChatGPT logins**. New managed accounts select that backend explicitly through the official login command. It does not import OS-keyring/auto credentials, API-key logins or externally managed tokens. For a keyring-based existing setup, use `xswap add --login` to create an independent login instead of copying a potentially stale `auth.json`. Managed enterprise requirements still apply through Codex itself.

Saved logins match by workspace (`accountId`) and stable ChatGPT member (`userId`); email and plan changes do not create a new account when both user IDs are known. Older logins or registries without a user ID require a shared nonempty email. Registry metadata stays in place, and a safely matched save, login or switch fills in the user ID. Missing owner evidence or multiple legacy matches require repairing the registration; xswap never assigns the current main-home login to an unknown saved owner.

Older registered homes physically separate from the main home resolve their user ID in memory from their saved identity token only when its workspace and known nonempty email match the registry. This includes adopted homes outside the store. Read-only commands leave the registry and credentials unchanged. Missing, unreadable or mismatched hints cannot match an installed main login; matching email-only legacy tokens retain their fallback. Owner labels may survive an unusable authentication mode, but using credentials still requires a complete ChatGPT login.

For an unresolved legacy slot, including one without a matching saved snapshot hint, keep the old slot and register the intended owner with `xswap add --login --email owner@example.com --slot UNUSED_SLOT`. Set its alias and directory mappings explicitly with `rename`, `map` and `unmap`; moving or swapping slots keeps mappings attached to their existing accounts. The old credentials and metadata remain until you explicitly use `remove`. Resolve multiple matching legacy registrations explicitly before retrying; `remove` retains credential homes.

## Development

```sh
cargo fmt --check
cargo test --locked
cargo clippy --all-targets -- -D warnings
cargo build --release --locked
```

See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) for reference-code attribution. The project is MIT licensed.
