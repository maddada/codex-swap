# xswap 本地验收单

在仓库根目录运行以下命令。

## 点击体验终端面板

在 Linux/macOS 的交互终端中，从仓库根目录执行：

```sh
python3 scripts/demo_workflows.py --ui
```

上半屏显示 personal、lab、work 的状态，下半屏是可点击的纵向菜单。默认高亮 Switch account。方向键移动，Enter 选择，Esc 逐级返回，Q 退出。演练使用隔离环境。

1. 打开 Switch account，进入独立的全屏选择页。点击 work 账号块中的任意一行，进入确认页。确认页默认高亮 Cancel。按 Esc 回到账号列表，再按 Esc 返回主菜单。[查看切换账号页截图](dashboard-switch.png)
2. 打开 Watch accounts，核对各虚构账号的剩余手动重置次数、各额度窗口的自动重置倒计时和洛杉矶时间（PST/PDT）。按 R 重读演示快照。[查看额度页截图](dashboard-watch.png)
3. 按 Esc 回到菜单，在 Theme 中选择 Graphite 或 Tide。进入 Run Codex，再选 work。假 Codex 会打印实际使用的账号与临时 home。
4. 重新打开演示，选择 Remove account 和 lab。先取消，观察 lab 仍在列表。再次选择并确认后，列表移除 lab，提示会显示保留的账号 home。新的演示会重新创建三个虚构账号。

Add account 提供保存当前主目录登录和打开 Codex 登录流程两种入口。保存当前登录会按 `xswap add` 的规则将该账号设为启动默认。在 Switch account 选好账号后，New launches only 设置新会话的默认账号。Unix 上安装用户级启动器后，直接运行 `codex` 也遵循这个默认值。Linux 上选 Switch running sessions too，会显示可重启的会话清单。确认后，xswap 切换主登录，并在原项目目录下逐个 resume 已保存的对话。遇到无法恢复的进程，页面列出 PID、可识别的终端和原因，可以返回或只更改新会话默认账号。macOS 和 Windows 提供 Switch main Codex login，需要先退出正在运行的客户端。选择页默认高亮 Cancel。Disable / enable account 控制该账号是否参与隐式选择。

使用自己的账号时，在交互终端执行 `./target/release/xswap` 或 `./target/release/xswap tui`。面板打开时会查询额度一次，之后可以手动刷新。要回放已有报告，可用 `xswap tui --from-json FILE`，账号操作仍作用于当前 registry。

## 无需账号的体验

Linux/macOS 下用 Python 3 运行演练。脚本在私有临时目录中导入三个虚构账号，将用户目录、主 Codex home、账号库和 Codex 可执行文件全部指向演练环境，退出后清理。

```sh
python3 scripts/demo_workflows.py target/release/xswap
python3 scripts/test_picker.py target/release/xswap
```

第一条命令输出各账号剩余额度及窗口重置时间，再输出四行 `OK`。第二条命令在伪终端验收实际选择、取消、Ctrl-C、终端设置恢复和等待期间的槽位变更。其中主登录为 personal，保存的启动默认为 lab，项目子目录启动时实际选 work。演练让假 Codex 收到固定 UUID 的 `resume` 和 `fork`，检查子进程实际读取的账号、参数、共享链接、SQLite 目录以及原始文件。随后验证私有历史冲突、单账号额度错误和在管道中调用选择器的失败路径。

单独查看示例额度也可以直接运行以下命令。该输入是 schema v1 报告，重置时间属于快照采集时刻。

```sh
target/release/xswap usage --compact --from-json tests/fixtures/usage-v1.json
```

## 工作流对照与验收入口

| 工作流 | claude-swap 参考行为 | xswap 交付与用户收益 | 验收入口 |
| --- | --- | --- | --- |
| 添加、重新登录 | 保存当前登录、原槽位重登，也可直接添加令牌 | 已有快照及 Codex 原生登录、设备授权、邮箱/身份核对；重登在独立 staging home 验证所有者，令牌刷新归 Codex | `add --help`、`login --help`，错账号与回滚见 `tests/login_staging.rs`、`src/account_state/tests.rs` |
| 列表、状态 | 列槽位并读用量，status 查当前账号 | 保留离线 list/status 和原 JSON；新增 resolve，用相同选择规则解释指定目录下一次启动 | 对照 `status --json`、`resolve --json` 与演练中的子进程 |
| 额度、重置 | 5h/7d 及模型窗口，支持 weekly-only | 已有单账号报告和 pacing；紧凑视图按窗口实际时长并保留 scope，便于区分核心和模型窗口 | `usage ACCOUNT`、快照演练 |
| 多账号总览 | list、watch 综合显示 | 新增 `usage --all --compact` 和报告回放，保留每个账号错误、未知值和真实 0%；部分失败仍给出成功行和非零退出码 | 演练开头的完整快照及混合错误 |
| 启动与参数 | `run ACCOUNT -- …` | 已有逐参数转发、子进程退出码透传及凭据环境隔离；可事先查看生效的 home | `resolve ACCOUNT`、演练中的 resume/fork |
| 并行账号 | Claude session profile 与主登录并存 | 已有永久账号 home 和租约，主登录匹配时用主 home，其他账号用各自保存的 home | 两个终端分别执行 `run ACCOUNT`；主登录与子进程对照见演练 |
| 目录映射 | 最近祖先优先 | 已有 map/unmap，新增显示实际命中的目录；显式账号优先，禁用的映射账号会给出错误 | 演练从映射的子目录执行 resolve 和 run |
| 历史、接续 | 默认共享并合并 Claude 私有历史 | 按 Codex 机制显式启用，之后记住偏好。共享 transcripts、索引、writer locks 和 SQLite 目录；保留有冲突的私有历史 | 演练检查相同 UUID、共享文件与私有冲突；原生恢复需在真实 Codex 确认 |
| 备份、迁移 | export/import，可 force 覆盖或全量备份 | 已有明文账号备份与新 home 导入，支持槽位重映射，避免覆盖已有所有者；会话文件和目录映射留在原机 | 演练用合成备份启动；`export --help`、`import --help` |
| 交互式选择 | 裸 cswap 打开 TUI，可在面板切换 | 裸 `xswap` 或 `xswap tui` 打开可点击面板；另有单次 `run --pick`，保留现有非交互调用 | TTY 中选择账号；演练覆盖管道拒绝 |
| 监控与自动切换 | watch/auto 按额度轮询并切换，可设置阈值与优先级 | 自动策略依目标上游约定留给消费者。集成通过按需 JSON 报告取数；全局切换沿用受保护的 switch，跨账号继续工作须在适当时机退出旧进程并重新启动 | `usage --all --json`、显式 `switch ACCOUNT`；参见 README 的 JSON interface for integrations |

参考实现依据为 `src/claude_swap/cli.py`、`session.py`、`autoswitch.py`、`mappings.py`、`transfer.py` 和相应测试，尤其是 `test_oauth_weekly_only.py` 对未知用量的区分。目标的认证/租约、窗口解析、共享与切换策略分别见 `src/launch.rs`、`src/usage_model.rs`、`src/sharing.rs`、`src/cli.rs` 和 README。可以通过 `codex resume --help` 和 `codex fork --help` 核对已安装版本支持的选项。

## 重跑仓库检查

在已配置 Cargo 的终端里运行：

```sh
cargo fmt --check
cargo test --locked
cargo clippy --all-targets -- -D warnings
cargo build --release --locked
```

## 使用真实环境时

从 checkout 设置绝对路径，以便在各个项目目录中调用同一版本。

```sh
xswap="$(pwd)/target/release/xswap"
"$xswap" list --json
"$xswap" status --json
"$xswap" resolve --json
"$xswap" usage --all --compact
```

`status.active` 表示与主 home 当前身份匹配的保存账号，`launchDefault` 为保存的默认槽位。`resolve` 显示选择来源、匹配目录与将使用的 `CODEX_HOME`。实时额度命令会逐账号查询服务，保留禁用账号；应根据各账号的实际订阅、服务报告的时限和登录状态核对结果。

在交互终端执行下列命令。按提示输入已列出的槽位（例如 `2`）并回车，Codex 应在当前终端启动。用 Ctrl-C 取消选择，再用 `status --json` 核对全局登录与默认槽位。

```sh
"$xswap" run --pick
```

已有共享历史时，先在原会话记下 UUID 并退出旧进程。下例把 `work` 换为已保存的目标账号，输入刚才的 UUID。要继续原线程选 resume，要独立分支选 fork。首次使用 `--share-history` 成功后该账号会记住共享设置。

```sh
printf '%s ' 'Session UUID?'
IFS= read -r session_id
"$xswap" resolve work
"$xswap" run work --share-history -- resume "$session_id"
# 或 fork
"$xswap" run work --share-history -- fork "$session_id"
```


## 切换并重启会话（Linux）

需要 tmux。分别在两个项目终端运行 `xswap run personal --restartable`，或从面板的 **Run restartable Codex...** 选择账号。这个启动方式启用共享对话历史。各自完成一轮并记下会话 UUID，再从第三个终端执行以下命令，或从面板选择 **Switch account...**：

```sh
xswap switch work --restart-sessions
```

核对询问中列出的会话 UUID、工作目录和目标账号。可以先取消一次，验证原会话仍在运行。确定要交接后确认，两个原终端应分别自动接回各自会话。也可以用输出中的 tmux attach 命令查看全部窗口。逐个核对工作目录、会话 UUID 和账号，并切回第一个账号，验证原终端能继续使用同一个窗口。正在生成的回复或正在执行的工具不会自动重放。

无真实账号的端到端验收使用独立 Linux PID 和挂载命名空间、临时账号和两个带锁的虚构 Codex 进程。需要 `unshare`、`mount`、C 编译器、tmux，以及启用非特权用户命名空间的 Linux 内核。在 checkout 根目录运行：

```sh
python3 scripts/test_restart_sessions.py target/release/xswap
```

该脚本会先检查 PID 命名空间和私有 `/proc`，再创建测试会话。它覆盖拒绝非终端调用、停止策略设为 `never`、混入无法确认的进程、确认期间新增会话、缺少 tmux，以及鼠标点击取消和确认。随后脚本验证连续切换两次后两个会话的 UUID、工作目录保持一致，受管终端始终连接自己的窗口，并模拟一个会话恢复失败，检查实际账号、另一个会话和失败窗口。所有切换和信号操作都在这个隔离环境内执行。
