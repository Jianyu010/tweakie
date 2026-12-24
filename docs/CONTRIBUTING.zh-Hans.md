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
6. **审查与合入。** CI 在 GitHub-hosted runner 上直接运行 `check` 和 `hygiene`（改到 Rust
   文件时还包括 `Rust`）。所有者与 writer 的 PR 保持内部流程：tier 1 通过后自动运行 AI 评审，
   `merge-gate` 变绿后自动合入。

   外部贡献者的 PR 按以下规则处理：
   - 每位外部作者同时最多有 2 个打开 PR（含 draft）；超限新开的 PR 会被评论并关闭，分支保留。
   - 修改 CI 定义文件（`.github/`、根目录 `GNUmakefile`/`makefile`/`Makefile`、`scripts/ci_*.py`、`scripts/tests/`、`scripts/__init__.py`、`conftest.py` 或根目录/`scripts/` 下 pytest 配置）或
     `.github` workflow 树与 base 不一致的 PR 不信任其 CI 结果：不自动批准、不自动审查、不自动
     合并，转维护者人工审查。
   - 外部 PR 的 workflow run 需审批。在额度内（每 PR、每作者 7 天各 8 个 CI head），gate 核对
     当前 head、base、来源、workflow 树与当前 `main` 后自动批准当前 head 的 tier-1 run。
   - 当 tier 1 在精确的当前 head 上通过（非 draft、无 `pr/hold`、无冲突、head 独占、base 为
     当前 `main`，且 diff 完整：1–25 个文件、总改动 ≤1000 行、请求 <45KB），gate 自动运行严格
     JSON 的 fork review。审查 run 每 PR、每作者 7 天各最多 8 次，外部审查同时只占 1 个槽。
     有 finding、无效或截断输出会关闭自动路线；修复 finding 后推送新 commit。协作者（目前是
     [@Jianyu010](https://github.com/Jianyu010) 和 [@tong493](https://github.com/tong493)）也可
     手动添加 `ai-review` 触发或强制 OpenCode 评审，不受作者额度限制；按 finding 修复，并逐条
     回复（`F2: fixed in <commit>` 或 `F2: won't change because ...`）或解决对应 thread。
   - 窄范围公开文档（`README.md`、`docs/README.md`、`docs/CONTRIBUTING.md`、
     `docs/CONTRIBUTING.zh-Hans.md`；≤6 个文件、≤200 改动行；只能新增/修改，不能删除、重命名、
     符号链接或可执行文件；需关联 issue）只有在协作者添加 `pr/docs-approved` 范围确认标签、
     fork review 零 finding、所有 CI 通过，且合入树与当前 `main` 仍匹配时，才会排在内部 PR 之后
     自动合入。新推送、改 base、重新打开或移除标签都会使旧确认失效。
   - 其余外部 PR 在 `merge-gate` 变绿后由协作者手动合入。
   - `pr/hold` 可暂停任何 PR 的自动合入。
