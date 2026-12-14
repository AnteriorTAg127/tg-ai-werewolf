# 验收清单（ACCEPTANCE）

> 用途：早上验收时逐项打勾。每条都给出**命令/操作**与**期望结果**；不需要读代码。
>
> 懒得逐项跑：`./scripts/selftest.sh` 会一次性执行 §1–§2 的全部检查并打印 ✓/✗。

## 1. 工程与质量门

| # | 操作 | 期望 |
|---|---|---|
| 1.1 | `cargo fmt --all -- --check` | 无输出、退出码 0 |
| 1.2 | `cargo clippy --workspace --all-targets -- -D warnings` | 无 warning |
| 1.3 | `cargo test --workspace` | 208 例全绿（core 规则向量 / tg 主持 / app 房间 / ai） |
| 1.4 | `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` | 无文档警告 |
| 1.5 | CI（GitHub Actions `check`） | 最新 main 绿 |
| 1.6 | `WEREWOLF_FUZZ_SEEDS=20000 cargo test --release -p werewolf-core --test fuzz_actions` | 深度浸泡：20000 种子 × 400 动作，无 panic（本机 0.8s） |
| 1.7 | `WEREWOLF_STRESS_GROUPS=200 cargo test --release -p werewolf-app --test stress_rooms -- --ignored` | 多群长浸泡（默认 200 群，300s 预算） |

## 2. 启动

| # | 操作 | 期望 |
|---|---|---|
| 2.1 | `./target/release/werewolf-app --check config.toml` | `config check ok board=… seats=… db=…` |
| 2.2 | 正常启动 | 日志出现 `Bot 已上线 username=…`、`Bot 在本群是管理员`、`监看面板已启动` |
| 2.3 | `curl http://127.0.0.1:8787/healthz` | `{"status":"ok",…}`（免 token） |
| 2.4 | 重启进程 | 日志 `恢复体检 … → 已恢复` 或 `空报名残留 → 启动时忽略`；不误报 |

## 3. 群内基础流程（six 板）

| # | 操作 | 期望 |
|---|---|---|
| 3.1 | 6 人 `/join` | 全员默认禁言；Bot 私聊确认座位 |
| 3.2 | `/start` | 开局播报；未入座者发言被删 |
| 3.3 | 夜晚 `/kill`、`/check`、`/save`、`/poison` | 仅对应角色私聊可下；他人收到“不是你” |
| 3.3b | 夜间分段顺序 | 守→狼→预→女巫解药→女巫毒药逐段推进；错段动作被拒绝并提示当前段 |
| 3.3c | 状态板夜段 | 夜间状态板显示「黑夜 · 当前段」，切换夜段时随之更新 |
| 3.4 | 禁言台账持久化 | 每次禁言先落 SQLite 台账、解禁即销账；`kill -9`/断电后重启，启动时按台账逐人解禁，绝不会出现「被永久禁言」；重启后每局第一次心跳再按真实阶段重发一次全部座位权限（纠偏），VoiceEngine 记忆丢失也不影响 |
| 3.4 | 白天依次发言 | 只有当前发言人能说话（解禁），计时到自动下一位 |
| 3.5 | `/vote 12` 或投票按钮/原生投票 | 计票正确；平票→PK；再平→无人出局 |
| 3.6 | 猎人死亡 | 私聊 `/shoot 座位`，超时自动放弃 |
| 3.7 | 游戏结束 | 公布胜负与复盘；全员解除禁言 |
| 3.8 | 第 1 夜与第 2 夜各看一次私聊 | 狼人（含队友列表）/预言家/女巫/守卫**每夜**都收到行动提示 |
| 3.9 | 狼人 `/kill 4` 后问女巫 | 女巫私聊收到「4 号被狼人刀了」 |
| 3.10 | 白天轮到你发言 | 私聊收到「🎤 轮到你发言（第 N 天，X 号）」 |
| 3.11 | 投票开启 | 每个存活玩家私聊收到「🗳 投票开始」 |
| 3.12 | 私聊 `/my` | 身份卡 + 当前阶段能做什么（狼人看到 /kill，女巫看到刀口） |
| 3.13 | 发 `/history` | 私聊回「本群最近 N 局」，每行含板子/天数/胜负 |
| 3.14 | 发 `/rules` | 回板子名/人数、各角色数量、屠边或屠城说明 |
| 3.15 | 面板时间线点「复制复盘」 | 剪贴板得到 Markdown（`#序号 [kind] 文本`），只含当前可见事件 |

## 4. 变体（可选抽查）

| # | 操作 | 期望 |
|---|---|---|
| 4.1 | `nine/twelve/twelve_guard` 板子 | 角色数量、屠边判定符合 `RULES.md` §2/§8 |
| 4.2 | `/sheriff`（警长） | 上警发言→投票→警徽 1.5 票；死亡可移交/撕毁 |
| 4.3 | `/explode`（自爆） | 仅白天、仅狼；立即入夜；原生投票同步关闭 |
| 4.4 | 白痴被投 | 翻牌免死、失去投票权、不能发言 |
| 4.5 | `/demo`（`ai.demo_mode=true`） | 全 AI 演示局可跑通 |

## 5. 监看面板

| # | 操作 | 期望 |
|---|---|---|
| 5.1 | 浏览器打开 `http://<host>:8787/?token=<token>` | 能看到房间列表、阶段、倒计时、身份列 |
| 5.2 | 无 token 访问 `/api/games` | `401`；带错 token 也 `401` |
| 5.3 | 对局中查看详情 | 事件流、复盘、AI 提示词（若开启）可见；倒计时每秒递减 |

## 6. 部署物料

| # | 检查 | 期望 |
|---|---|---|
| 6.1 | `deploy/tg-ai-werewolf.service` | 可直接 systemd 安装（路径/用户/日志目录注释齐全） |
| 6.2 | `Dockerfile` + `deploy/docker-compose.yml`（需 Docker 环境） | `docker compose up -d --build` 可起；`/healthz` 通过（本机未装 Docker，此项请在有 Docker 的机器执行） |
| 6.3 | `deploy/healthcheck.sh` | `/healthz` 不通时回退 `--check` |
| 6.4 | `scripts/backup.sh` / `scripts/status.sh` | 备份 SQLite（含 WAL）；状态汇总可读 |

## 7. 明确未实现（勿当缺陷）

- Webhook 接入（仅长轮询；无 `[net].mode` 键）
- 警长“指定发言顺序”（v2 规划，见 `RULES.md` §4）
- 多语言 i18n（当前中文）
- 真机 AI 对局需要 `LLM_API_KEY`；无 key 时 AI 补位自动停用（只影响 AI 玩家）
