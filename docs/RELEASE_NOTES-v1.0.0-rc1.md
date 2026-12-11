# tg-ai-werewolf v1.0.0-rc1（发布候选）

> 面向“9/12 人标准局 + AI 补位 + 后台监看”的首个可部署版本。MIT。
> 借鉴并致谢：[astrbot_plugin_werewolf](https://github.com/libin99527/astrbot_plugin_werewolf)、[ai-werewolf](https://github.com/guyu0327/ai-werewolf)（详见 NOTICE）。

## 亮点

- **逐人禁言发言权轮转**：入局默认禁言，只在你的发言窗口解禁；超时自动闭麦；发言窗口内发言后立即闭麦；非发言座位的消息由 Bot 删除（防剧透/防串话）。
- **完整规则引擎**（Rust，纯函数、可复现）：9 人 / 12 人板、狼队夜刀（含空刀/平票策略）、预言家、女巫（解药/毒药互斥）、守卫（同守同救死）、猎人（可开枪）、白痴、警长竞选 + 警徽（移交/撕掉 + 警徽流）、遗言、投票与 PK（含警长 1.5 票、平票再投）、自爆（瞬移入夜并禁言）、AI 主持。
- **真机器人**：teloxide 轮询、`api_base`/HTTP 代理、命令菜单、群内一键入座深链、禁言/解锁幂等与崩溃后兜底恢复。
- **AI**：主持人（宣告/复盘）、7 家 AI 对局（`ai-werewolf` 提示词思路：私有上下文 + 裁决），OpenAI 兼容端点，llm_usage 记录。
- **后台监看**：只读 `:8787` 面板（token 鉴权、POST 也拒），无头浏览器截图友好、Sentry 式状态板；`/healthz` 供探活。
- **运维**：`--check` 体检（token/群成员/生成祝福/同名命令/面板端口/磁盘写权限）、`scripts/selftest.sh`、Dockerfile/compose、systemd unit、DEPLOY/SMOKE/FAQ/ACCEPTANCE 文档、SQLite 快照自动恢复、快照库自动 `0600`。
- **工程**：170+ 单测/集成测试；`WEREWOLF_FUZZ_SEEDS` 长浸泡（本机 2 万种子 ≈ 800 万动作无 panic）；CI fmt/clippy/test/rustdoc 全绿。

## 快速开始

```bash
git clone https://github.com/AnteriorTAg127/tg-ai-werewolf && cd tg-ai-werewolf
export TG_BOT_TOKEN=...        # 配置里只写变量名 bot_token_env = "TG_BOT_TOKEN"
cp docs/config.example.toml config.toml   # 填 [game].allowed_chats、[net].proxy_url、[monitor].token（如需要）
./target/release/werewolf-app --check config.toml && ./target/release/werewolf-app config.toml
```

详细见 README、SMOKE.md。

## 明确未实现（勿当 bug）

警长“指定发言顺序”、Webhook、i18n、真机 LLM 对局需自备 key。

## 致谢

规则与设计参考上文两个仓库（MIT），新增实现同样以 MIT 发布。出问题请走 Security Advisory 私有报告漏洞。
