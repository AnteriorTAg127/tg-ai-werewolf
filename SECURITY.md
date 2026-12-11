# 安全策略

## 报告方式
请通过 GitHub Security Advisory（仓库 Security 页 → Report a vulnerability）私下报告，**不要**公开 issue。

## 范围
- 规则引擎状态机越权/绕过（例如非狼人刀人成功、死人发言）；
- 权限服务：禁言未按矩阵执行、越权解锁、快照恢复失败导致群体禁言残留；
- Bot token / 面板 token 泄露路径；
- 面板只读端点的越权（应无写端点）；
- 依赖漏洞（`cargo audit` 结果可直接贴）。

## 已知设计
- 面板含 god view（狼队现场、AI prompt），按机密对待；
- 无 webhook，纯轮询；无多租户；
- `werewolf.db` 含身份映射，Unix 下自动 `0600`。

## 不在范围
- 游戏平衡/概率争议（走 issue，不视为漏洞）；
- 明确列在 `docs/ACCEPTANCE.md` “未实现”里的 v2 功能。
