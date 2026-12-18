# 为 Tweakie 做贡献

[English](CONTRIBUTING.md) · [简体中文](CONTRIBUTING.zh-Hans.md)

仓库规则先读 [AGENTS.md](../AGENTS.md)。本地检查与平台证据见
[verification.md](procedures/verification.md)。

## 参与方式

代码、文档、测试与用例、问题反馈与想法、翻译（[i18n](i18n/README.md)）。不要求同时有 macOS 和
Windows：只做其中一个平台也可以，在你能用的系统上构建并验证，并在 PR 里说明没能运行的部分。

## 流程

1. **查找或创建 issue。** 先搜索已有 issue，没有合适的就新建一个说明问题或想法。打算动手就在
   issue 下评论。一个 issue 对应一个问题，无关的问题另开 issue。
2. **建分支。** 从 `main` 切出，命名为 `<type>/<short-desc>`（例如 `fix/windows-hotkey-repeat`）。
3. **写代码。** 一个 PR 只解决一个问题。遵守 [AGENTS.md](../AGENTS.md) 的边界规则；修 bug 先写
   一个会失败的测试。推送前运行 `make check` 和 `make rust`；Windows 上没有 `make`，用 `py -3`
   直接运行 Makefile 里对应的命令。
4. **提交。** 标题用 Conventional Commits（`type(scope): summary`），正文说明为什么；用
   `Refs #N` 引用 issue。用 git 配置你的姓名和邮箱，使 commit 带上作者信息；合著者用
   `Co-Authored-By:`。
5. **推送并提 PR。** 按 PR 模板向 `main` 提 PR。PR 标题同样是 Conventional Commit，描述里必须有
   `Closes #N` 和平台证据。未完成时先开成 draft。
6. **审查与合入。** CI 运行 `check` 和 `hygiene`。外部贡献者的 PR 由协作者（目前是
   [@Jianyu010](https://github.com/Jianyu010) 和 [@tong493](https://github.com/tong493)）加上
   `ai-review` 标签，随后 AI 评审在 PR 当前 head commit 上发布 findings。修复 blocking findings，
   逐条回复（`F2: fixed in <commit>` 或 `F2: won't change because ...`）或解决对应 thread，并向
   同一分支推送新 commit；标签保留，每个新 commit 都会重新评审。检查通过且评审没有问题后
   `merge-gate` 变绿，由协作者手动合入。所有者与 writer 的 PR 变绿后自动合入；`pr/hold` 可暂停
   自动合入。
