# tg-ai-werewolf 🐺

[![ci](https://github.com/AnteriorTAg127/tg-ai-werewolf/actions/workflows/ci.yml/badge.svg)](https://github.com/AnteriorTAg127/tg-ai-werewolf/actions/workflows/ci.yml)

在 Telegram 上跑完整狼人杀的 Rust 机器人：真人入座、Bot 当法官、AI 补空位，**用「默认禁言、轮到谁才解禁谁」实现发言权轮转**，另带本地 Web 监看与整局回放。

> **当前状态**：计划已批准（M0–M6 全做）。已完成 **M0 工程骨架**、**M1 引擎核心**（板子/角色/夜间结算/计票/狼刀/胜负/视角隔离）、**M2 主持层**（禁言状态机、状态板、投票、计时器）、**M3 持久化**（SQLite 快照 + 事件增量落库 + 杀进程重启续跑）、**M4 AI 决策层**（分层 prompt、结构化输出、纠错重试、规则回退、Trace 落库；AI 补位 + 夜间/发言/投票自动行动）、**M5 监看面板**（axum + SSE 实时事件流/`tick` 倒计时、按序号回放、`vis` 可见性过滤、AI 推演查看、Bearer/`?token=` 鉴权）**M4 收尾**（AI 法官播报、局后复盘入库、`/werewolf demo` 全 AI 演示局、`ai.max_fill` 生效）与 **M6**（`/werewolf doctor` 权限自检、`/werewolf unlock-all` 全员解禁、8 群并发压测、`--check` 自检与容器/服务单元）。
>
> 上线后迭代：安静大厅（人来发起）、每夜私聊提示、发言/投票/遗言/警徽提醒、私聊 `/my` 身份卡与行动建议、`/history` 战绩、`/rules` 板子说明、`/status` 当前发言人、跨局历史隔离与恢复、「复制复盘」——详见 [PLAN 变更记录](docs/PLAN.md)。
> 验收：**190 项测试全绿**（单测、JSONL 黄金用例回放、2 条 `compile_fail` 视角泄露用例、禁言/状态板/投票/警长/崩溃恢复/AI 全流程/面板 HTTP 集成、8 群并发压测、随机动作风暴）。

## 借鉴声明（Attribution）

本项目是**独立 Rust 实现**，未复制任何上游源码。规则、板子配比、prompt 分层手法与产品形态借鉴自以下两个 **MIT** 项目，逐条映射见 [`docs/UPSTREAM.md`](docs/UPSTREAM.md)，上线前真机验证见 [`docs/SMOKE.md`](docs/SMOKE.md)，许可全文见 [`LICENSES/`](LICENSES/)：

| 上游 | 版权 | 借鉴点 |
|---|---|---|
| [libin99527/astrbot_plugin_werewolf](https://github.com/libin99527/astrbot_plugin_werewolf) | © 2025 Bin Li, MIT | 板子与角色配比、板子校验思路、阶段拆分与超时配置语义、AI 补位与 AI 复盘的形态、「阶段静场 + 发言时解禁」的秩序思路 |
| [guyu0327/ai-werewolf](https://github.com/guyu0327/ai-werewolf) | © 2026 guyu0327, MIT | 事件驱动引擎与按座位过滤的可见性、`private_ledger`/`grounding_facts` 事实锚定分层、历史压缩策略、夜晚结算与警长加权票裁定、SSE 事件总线的监看形态 |

两者均为 MIT 许可，本项目同样以 [MIT](LICENSE) 发布；如发现归属遗漏请提 issue。

## 它和 QQ 版狼人杀机器人的区别

| 老做法（QQ/AstrBot） | 本项目（Telegram） |
|---|---|
| Bot 必须是群主，改群昵称、设管理员 | 只需**管理员 + 限制成员**权限 |
| `set_group_ban` 封 30 天，全群禁言 | **逐人** `restrictChatMember`，**只锁入座玩家**，群友照常聊天；不设到期时间 |
| 文本指令刷屏（`办掉 3`、`投票 4`） | 内联按钮 + 置顶状态板（原地编辑，不刷屏） |
| 全员禁言期间谁都不能说话 | 轮到谁发言才解禁谁，单人单轮限条数、限时长 |
| 角色卡渲染成图片（2 MB 字体） | 纯文本 + emoji，无额外资源依赖 |
| 白天投票靠刷消息 | 原生**非匿名 Poll**（存活 ≤10）；>10 人自动切按钮计票 |

## 特性

**已实现**

- 板子：`six`（2 狼 2 民 预女）/ `nine`（3 狼 3 民 预女猎）/ `twelve`（4 狼 4 民 预女猎白）/ `twelve_guard`（4 狼 4 民 预女猎**守**）；配比带校验，未知板子拒绝开局
- 机制：夜间严格分段（守卫→狼人→预言家→女巫解药→女巫毒药）、轮流发言、原生 Poll/按钮投票、平票 PK、遗言、猎人开枪（被刀/被投/被毒均可）、白痴翻牌免死、守卫不可连守、女巫同守同救即死、屠边胜负、`max_days` 平局兜底
- 警长（v1）：第 1 天 `/sheriff` 上警/退水 → 竞选发言 → 投票（候选人不可投自己，`twelve` 板警长同权）→ 警长 1.5 票（`[sheriff].vote_weight`）；
  警长死亡 `/badge 座位|0` 移交或撕毁，超时按 `[sheriff].badge_on_death`（默认 `transfer` 随机移交），状态板/面板显示 👑
- AI：补位（真人先到先得）、`/addai [座位]` 大厅加 AI / `/kickai 座位` 移出（ASTR 的「小咪加入」对应物）、主持播报、局后复盘、全 AI 演示局、按角色夜间行动与自动投票
- 板子：6/9/12 人经典、12 人守卫、`board="custom"`+`custom_roles` 自定义配比（`Config::board()` 校验并生效）
- 机制：女巫自救/双药细则、守卫连守与同守同救、猎人被毒开枪、狼人自爆（`/explode`）、白痴翻牌、警长竞选/警徽、PK 与随机放逐，全部按 `config.toml` 生效
- 私密：角色卡、队友、查验、药水、夜间行动全部走私聊；入座走 `https://t.me/<bot>?start=join_<群id>[_座位]` 深链
- 监看：本地 Web 面板（axum + SSE + 回放 + 倒计时 + 操作台），可看 AI 每次决策的两轮 prompt/原始响应与 retry；操作台可「结束本局 / 全员解禁 / 踢座位」（`monitor.allow_admin`，默认开）
- 健壮：事件溯源持久化（SQLite WAL，`kill -9` 后重启续局）、禁言状态自愈、拉取失败指数退避

**规划中（未实现，勿在真机依赖）**

- 警长指定发言顺序（v2；RULES §4 已注明本版不含）
- Webhook 接入（未实现；当前仅长轮询；`[net]` 只有 `proxy_url`）
- 全站 i18n（`language` 字段预留）

## 控制台（后台监看）

浏览器打开 `http://<bind>/?token=<monitor.token>`（Bearer 也可）。深色随系统自适应，手机单列、桌面双栏。

| 浅色 · 桌面 | 深色 · 桌面 | 回放（拖到第 3 条） | 手机 |
|---|---|---|---|
| ![dashboard light](docs/screenshots/dashboard-light.png) | ![dashboard dark](docs/screenshots/dashboard-dark.png) | ![dashboard replay](docs/screenshots/dashboard-replay.png) | ![dashboard phone](docs/screenshots/dashboard-phone.png) |

- 对局列表：进行中/全部切换，已结束对局标灰可回看；一眼看到阶段、天数、存活比例
- 倒计时环：按 `deadline_at` 秒级走动，≤10 秒变红；点击座位可看“该座位可见”的事件
- 席位：角色配色、👑 警长、出局 ✕、得票数；可一键“隐藏身份”（投屏/截图不怕漏身份）
- 实时票型：按目标聚合，得票条形 + 投票人名单，最高票高亮
- 时间线：搜索、可见性过滤（公开/私聊/狼队/法官）、SSE 实时追加、断线轮询兜底；**回放**滑块拖到任意事件序号，只显示截止到那一刻的现场
- 历史统计：已结束对局数、好人/狼人胜率、平局、平均天数、AI 座位占比（`GET /api/stats`，只读聚合）
- 独立统计页 `/stats`：胜负卡片、按板子、角色存活率、最近结束对局（胜者筛选/天数排序、可点回面板定位对局；SSE 实时刷新，局结束立刻计入）
- 「历史统计」详情：按板子的胜负、各角色出场/存活率（`GET /api/stats`）
- PWA：`/manifest.webmanifest` + `/sw.js`（离线壳、接口永不缓存），手机可「添加到主屏幕」；安装要求 **HTTPS 或 localhost**（见 `docs/DEPLOY.md` §10）。统计页 `/stats` 同样内嵌在面板服务里
- 操作台（`monitor.allow_admin=true`）：**结束本局**（管理员终局，玩家保持禁言）、**全员解禁**、**踢座位**（仅报名阶段）、**命令操作台**（输入任意 `/werewolf …` 管理员命令，如 `/werewolf start`、`extend 60`、`pause`；带本机历史命令下拉与「状态 / +60s / 暂停 / 继续 / 终局」一键按钮，不落库——面板只发意图，执行仍走房间线程里的管理员命令链路；面板下发的命令回执发在群里，不会出现 chat not found）——只读面板（独立部署）会返回 501
- AI 轨迹：每次决策的 prompt / 原始响应 / 重试；原始 JSON 可导出
- 鉴权：`monitor.token` 或 `?token=`；401 时进入锁定态，不做无意义重试

> 想先看看界面：`cargo run -p werewolf-monitor --example panel_demo`，然后打开 `http://127.0.0.1:8990/?token=demo`（内存演示数据，不连 Telegram）。

## 快速开始

### 方式 A：下载现成二进制（Linux x86_64）

从 [Releases](https://github.com/AnteriorTAg127/tg-ai-werewolf/releases) 下载 `tg-ai-werewolf-vX.Y.Z-linux-x86_64.tar.gz`（附 sha256）：

```bash
tar xzf tg-ai-werewolf-vX.Y.Z-linux-x86_64.tar.gz
cp config.example.toml config.toml          # 填 token / allowed_chats / 管理员
./tg-ai-werewolf --check -c config.toml     # 先自检（白名单为空会明确报错）
./tg-ai-werewolf -c config.toml             # 启动；面板默认 0.0.0.0:8787
```

### 方式 B：从源码构建

```bash
cp config.example.toml config.toml
cargo build --release --locked
./target/release/werewolf-app --check -c config.toml
./target/release/werewolf-app -c config.toml
```

非 Linux / 想用 Docker、systemd、反向代理：见 [`docs/DEPLOY.md`](docs/DEPLOY.md)。

> **大厅静默**：机器人不会在报名阶段刷群——玩家自己 `/join`（或点深链）、管理 `/start` 才会开局；开局前群里不发状态板。

## 文档

- [ROADMAP-v2.md](docs/ROADMAP-v2.md)：v2 候选（警长 v2 / AI 实局 / webhook / 12 人局 / i18n），需你拍板

| 文档 | 内容 |
|---|---|
| [`docs/CHEATSHEET.md`](docs/CHEATSHEET.md) | **命令速查表**（手机一屏操作：各阶段命令、按钮投票、警长、故障排查） |
| [`docs/UX.md`](docs/UX.md) | **交互设计说明**（群聊/私聊分工、禁言模型、按钮与命令、抢跑与计时、AI 语料、与 QQ 旧版差异） |
| [`CHANGELOG.md`](CHANGELOG.md) | **更新日志**：用户可感知的功能变化（面板/主持/引擎），与 `/healthz` 的版本号对应 |
| [`docs/DESIGN-NOTES.md`](docs/DESIGN-NOTES.md) | **设计决策记录**：禁言矩阵、身份隔离、纯状态机、原生投票、快照+事件、AI 校验回退、面板鉴权等取舍 |
| [`docs/PLAN.md`](docs/PLAN.md) | 实施计划（决策、状态机、禁言矩阵、配置表、里程碑） |
| [`docs/PLAN-V2.md`](docs/PLAN-V2.md) | **v2 功能提案（待审批，未实现）**：警长指定顺序 / Webhook / i18n / 新板子 |
| [`docs/QUICKSTART.md`](docs/QUICKSTART.md) | 10 分钟从零到开一局（前置条件、配置、验证） |
| [`docs/FAQ.md`](docs/FAQ.md) | 常见问题（Bot 不说话、隐私模式、禁言残留、AI 无 key…） |
| [`docs/SMOKE.md`](docs/SMOKE.md) | 发版前 23 条冒烟清单 |
| [`docs/REHEARSAL.md`](docs/REHEARSAL.md) | 排练手册：开房前置、脚本、常见失败处理 |
| [`docs/RELEASE_NOTES-v1.0.0-rc1.md`](docs/RELEASE_NOTES-v1.0.0-rc1.md) | rc1 发布说明（历史存档） |
| [`docs/RULES.md`](docs/RULES.md) | 面向玩家的规则书与争议裁定 |
| [`docs/TESTVECTORS.md`](docs/TESTVECTORS.md) | 黄金用例：结算 / 计票 / 狼刀 / 板子 / 胜负 |
| [`docs/UPSTREAM.md`](docs/UPSTREAM.md) | 借鉴映射与开源合规审计 |
| [`scripts/selftest.sh`](scripts/selftest.sh) | **一键自检**：fmt/clippy/测试/rustdoc/`--check`/`/healthz`/进程，一条命令出结论 |
| [`docs/ACCEPTANCE.md`](docs/ACCEPTANCE.md) | **验收清单**：逐项命令/操作与期望结果（工程门、启动、流程、面板、部署） |
| [`docs/DEPLOY.md`](docs/DEPLOY.md) | 部署与运维：前置条件、systemd、**长轮询**（Webhook 规划中）、面板安全、禁言残留清理 |
| [`docs/config.example.toml`](docs/config.example.toml) | 配置样例（已批准；默认值即线上默认） |

## 已知限制（Telegram 平台硬边界）

1. **Bot 无法限制群管理员/群主**：管理员玩家只能按 `perm.admin_player_policy` 三档处理（默认拒绝入座）。
2. **个体权限没有「清除」API**：局终只能回填群默认权限或原快照，属于近似还原。
3. **原生 Poll 最多 10 个选项**：超过 10 个候选（12 人局首日、警长候选 >10）时自动改用
   **内联按钮投票**（每人可重复点击改票，非法点击私聊提示），计票与关票逻辑不变；`/vote 座位` 仍可用。
4. **群 Bot 必须关闭 privacy mode**（BotFather `/setprivacy` → Disable），否则收不到玩家自由发言文本。
5. **仅支持超级群**：逐人权限限制在普通群不可用。

## 许可证

[MIT](LICENSE) © 2026 AnteriorTAg127。上游致谢见 [NOTICE](NOTICE)。
