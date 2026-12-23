# Holt 上下文调研 · 工具输出过滤实验

2026-12-23 · [产品路线图 P0](ROADMAP.md) · Holt `5ec2f856` · [RTK `a73d9bb7`](https://github.com/rtk-ai/rtk/tree/a73d9bb7546d175c1fcf2cf3bc9a0dd3e1bd6caa)。调研基线如上，工作树已接入默认关闭的实验。

## 当前实验

在 **设置 → 通用 → 工具输出（实验）** 的过滤模式下拉菜单切换。选择保存在设备的 `output-filter.json` 中，下一轮主聊天生效，运行中的任务和已有 History 不变。

| 模式 | 模型与 History | 本机额外数据 |
| --- | --- | --- |
| 关闭（默认） | 原有输出 | 无过滤统计、无额外日志 |
| 仅统计 | 原有输出 | 在内存中按工具类别统计可精简次数和预估差值 |
| 开启 | 有净节省时返回精简结果及 `read` 路径 | 按类别统计实际替换次数与估算差值，保留可回读原文 |

建议先用仅统计模式正常工作，在设置里点「刷新」，再用开启模式在新聊天中对照类似任务。两个模式独立累计，重启引擎清零。分母只计进入过滤规则的文本结果。节省量按 Holt 的文本估算器计算，已扣除回读提示和路径。原文回读只统计「开启」模式下成功读取当前聊天日志的调用。「仅统计」模式读取旧日志不会增加该计数。该数字不能直接推算整段会话用量、缓存命中、费用或质量。Context Usage 仍展示实际上下文。

[过滤规则](../crates/engine/src/tools/output_filter/filters.rs) 只处理能识别的前台输出。优先保留证据。

| 场景 | 做法 |
| --- | --- |
| Cargo | 完整单套件、计数一致且至少 10 个通过时折叠通过用例。build、check、clippy 折叠连续进度，保留最后一条与报错 |
| pytest、Jest、Vitest、Go | 非零退出一律返回完整输出。成功时核对 pytest 用例数、Jest 套件数或 Vitest 文件数，Go 要求每个非空行都是完整的通过包汇总 |
| Git | status 合并连续相同状态，log 缩写重复作者。diff、porcelain 原样返回 |
| 依赖与日志 | 折叠已识别的 npm、pnpm 下载进度与构建脚本的连续相同行，标注数量 |
| 搜索与目录 | 原生 grep、ls 以及部分 rg、grep、find、ls 命令按相邻路径分组，保留行号、匹配文本和顺序 |
| 诊断 | 按相邻重复路径合并 TypeScript 或 path:line:column 形式的诊断，保留位置与正文 |

[引擎](../crates/engine/src/tools/output_filter/mod.rs) 不改命令、审批、退出状态或工具卡，不额外调用模型。管道、复合命令、已截断结果、超时、无净节省及无法写入恢复文件时沿用原文。子 Agent、后台任务、MCP 和文件读取不参与过滤。开启时的恢复文件可能含敏感信息，保存在 Holt 数据目录 `tool-output/<chatId>/`，删除聊天时尝试清理。关闭实验、回退消息和压缩不删除恢复文件。

[回放测试](../crates/engine/src/tools/output_filter/tests.rs) 使用固定格式样本对照两种实验模式。[脚本化会话测试](../crates/engine/tests/all/history_rpc.rs) 用模拟提供方验证三档、失败状态、工具卡、摘要输入、重启和回读。尚未用真实模型评估任务正确率、耗时和费用。

## 跨工具离线回放

用 `cargo test -p holt-engine --lib compares_the_same_results_in_both_experiments -- --nocapture` 复现。每个样本都特意构造 40 行可合并的重复结构。四个非 Cargo 测试框架使用通过样本，另测失败诊断和伪汇总的原样返回。表中为单条工具结果估算 Token，精简后已计入本次测试的临时文件路径。路径长度随设备变化。两档实验的估算一致，开启模式另逐字核对原文。此表验证各规则在命中时的行为，不能用来估计日常命中率。

| 固定样本 | 原文 | 精简后 | 减少 |
| --- | ---: | ---: | ---: |
| `cargo check` | 323 | 73 | 250 |
| `pnpm install` | 553 | 69 | 484 |
| `pytest -v` | 445 | 57 | 388 |
| `npx jest` | 443 | 65 | 378 |
| `vitest run` | 380 | 62 | 318 |
| `go test ./...` | 378 | 51 | 327 |
| `git status` | 290 | 226 | 64 |
| `git log` | 899 | 582 | 317 |
| `rg -n hello src` | 480 | 223 | 257 |
| `rg --files` | 340 | 180 | 160 |
| `npx tsc --noEmit` | 699 | 441 | 258 |
| `npm run build` | 382 | 74 | 308 |

## 最初假设

**先做一个可独立关闭的实验，只折叠标准 Cargo 测试报告里的大批通过用例名。** 保留失败、忽略、过滤、零执行、警告、退出状态和原文入口。第一轮仅在离线样本验证。保留现有 Context Usage、History、Compaction 与工具权限，不重写 shell 命令，不引入额外模型调用。

最值得验证的收益是让诊断信息在压缩时仍然可见。Holt 的 Bash 先保留输出的**尾部**。当这条结果以后进入 Compaction 的摘要区，序列化又只取其**开头 2,000 字节**。本次一个真实失败样本里，断言的左值起点从 10,517 移到了 512 字节，刚好从摘要输入之外移到了之内。模型能否正确利用它，还需任务对照。

## 从工具调用到下一次请求

| 环节 | 实际行为 | 对改动的约束 |
| --- | --- | --- |
| 组装 | [主聊天工具组装](../crates/engine/src/agent.rs#L2041) 按主聊天、子任务、模式和可用能力挂载工具。[tools.rs](../crates/engine/src/tools.rs#L1370) 把文件和 shell 绑定到工作目录与执行环境。 | 当前台 `bash` 是实验对象时，后台任务、终端、MCP 和权限判断均保持原行为。 |
| 执行 | [agent_loop.rs](../crates/core/src/agent/agent_loop.rs#L931) 完成调用后生成工具结束事件和带调用 ID 的结果消息。错误文本也会转成模型可见内容。[工具调用钩子](../crates/engine/src/agent.rs#L2613) 配置调用前权限检查和调用后处理。 | 只处理成功返回的 `AgentToolResult` 会漏掉最重要的失败报告。任何优化都必须保留错误标志和配对关系。 |
| 记录 | [Agent Loop](../crates/core/src/agent/agent_loop.rs#L298) 把结果加入当前推理序列。[Engine](../crates/engine/src/agent.rs#L1695) 在 MessageEnd 写入 History，在 ToolExecutionEnd 填充 Transcript，后者通过 [tool_output_full](../crates/engine/src/decode.rs#L163) 读取工具已返回的文本。 | 如果直接改工具返回值，用户的工具卡和下一次恢复也会变化。只改落盘 History 又会让运行中和恢复后的输入不一致。 |
| 请求 | [convert_main_messages](../crates/engine/src/agent.rs#L2173) 供正式请求和预览共用。[convert_to_llm](../crates/core/src/agent/harness/messages.rs#L176) 透传普通工具结果，转换压缩摘要。Engine 另行插入 MCP 引导消息。 | 若只在发送请求时裁剪，原始 History 仍参与压缩判断和摘要，不能据此声称已改善压缩。 |
| 观测 | [capture_context](../crates/engine/src/usage.rs#L278) 仅在有订阅时保留最新主请求快照。无快照时可构建下次请求的预览。[条目估算](../crates/engine/src/usage.rs#L453) 与 [展示用 JSON](../crates/engine/src/usage.rs#L709) 分开。 | 预览不能充当过去某次调用的实测。离线回放取结果文本，不把 JSON 展示层算进正文，也不能从未订阅的快照复原完整历史。 |
| 压缩 | [Engine](../crates/engine/src/compaction.rs#L54) 使用 [Core 默认值](../crates/core/src/agent/harness/compaction/compaction.rs#L181)，预留 16,384 Token，近期原文预算约 20,000 Token。[摘要请求](../crates/engine/src/compaction.rs#L241) 经 [serialize_conversation](../crates/core/src/agent/harness/compaction/utils.rs#L87) 对每条旧工具结果取前 2,000 字节，回退到 UTF-8 边界并附截断提示。 | 近期原文不受这次 2,000 字节限制。即使某条工具输出在本轮完全可见，也应另测它进入摘要区时还能看到什么。 |

## Holt 已经做了哪些限制

| 来源 | 进入模型前的处理 | 首轮策略 |
| --- | --- | --- |
| [前台 Bash](../crates/engine/src/tools.rs#L995) | stdout、stderr 各读至多 2 MiB，结束后按 stdout 再 stderr 交给捕获层。[捕获](../crates/core/src/agent/harness/utils/shell_output.rs#L164) 清理部分控制字符、去除回车，超过 [2,000 行或 50 KiB](../crates/core/src/agent/harness/utils/truncate.rs#L13) 留尾并写临时日志。[结果](../crates/core/src/agent/harness/tools/bash.rs#L192) 再附提示，非零退出走错误文本。 | 日志是已捕获并清理过的内容，无法恢复上游超限字节或原始交错时序。短输出默认没有日志。不能只读尾部就汇总整个测试。 |
| [Read](../crates/core/src/agent/harness/tools/read.rs#L210) 与 [图片](../crates/engine/src/tools.rs#L1469) | 文本先按 offset、limit 选择，再按默认行数和字节保留开头，提示续读位置。图片另有格式、尺寸和模型输入限制。 | 不按文件路径去重。相同路径可能对应不同版本、范围，或旧内容已经离开窗口。 |
| [Grep](../crates/engine/src/tools/grep.rs#L27) 与 [Ls](../crates/engine/src/tools/ls.rs#L21) | Grep 默认 100、上限 1,000，单行 300 字符、整体 50 KiB。Ls 最多 500 项并提示遗漏数量。 | 已有专用规则，不叠加通用日志过滤器。 |
| [Edit](../crates/core/src/agent/harness/tools/edit.rs#L243) 与 [Write](../crates/core/src/agent/harness/tools/write.rs#L90) | 成功正文是修改块数或写入字节数。Edit 的 diff 在 details 里。 | 保留简短回执和错误详情。 |
| [Web Search](../crates/engine/src/tools/web_search/mod.rs#L96)、[Web Fetch](../crates/engine/src/tools/web_fetch.rs#L29)、[MCP](../crates/engine/src/mcp/mod.rs#L350) | 搜索默认 5 条、至多 10 条，搜索和抓取正文各限 50 KiB。MCP 合并文本后限 100,000 字符，另提示丢弃的非文本块，Schema 可按提供方能力延迟加载。 | 字段含义和来源不同，不通用删 JSON 字段。 |
| [Read Chat](../crates/engine/src/tools/read_chat.rs#L17)、[后台命令](../crates/engine/src/tools/background.rs#L176) | 跨聊天读取默认 20 条、上限 32 KiB。后台进程状态提供输出尾部。 | 不把历史对话或仍在运行的日志当作一次完整的测试。 |
| [Agent](../crates/engine/src/subagents.rs#L1059) 与 [Workflow](../crates/engine/src/workflow/mod.rs#L641) | 子任务可交付文件，常规摘要用 o200k 限 12,000 Token，并保留结果文件。Workflow 的成功回传也用此限制。 | 沿用现有结果引用，保持子任务隔离。 |
| [提问](../crates/engine/src/tools/ask_user.rs#L53)、[计划](../crates/engine/src/tools/submit_plan.rs#L58)、[待办](../crates/engine/src/tools/todo.rs#L144)、[时间](../crates/engine/src/tools/current_time.rs#L67)、[日程](../crates/engine/src/tools/schedule_routine.rs#L158)、[模型设置](../crates/engine/src/tools/model_setup.rs#L1281) | 各工具生成回答、状态或操作回执，部分卡片信息单独存在 details 中。 | 保留用户回答和控制语义。 |

## RTK 源码对照

检查的是固定提交的源码，未安装、运行或引入 RTK。下方样本使用独立的最小折叠规则。

| 观察 | Holt 取舍 |
| --- | --- |
| [Cargo 分派](https://github.com/rtk-ai/rtk/blob/a73d9bb7546d175c1fcf2cf3bc9a0dd3e1bd6caa/src/cmds/rust/cargo_cmd.rs#L119) 遇到无法识别的子命令就透传。[run_test](https://github.com/rtk-ai/rtk/blob/a73d9bb7546d175c1fcf2cf3bc9a0dd3e1bd6caa/src/cmds/rust/cargo_cmd.rs#L475) 实际使用流式 CargoTestHandler，并非同文件的批量 filter_cargo_test。[处理器](https://github.com/rtk-ai/rtk/blob/a73d9bb7546d175c1fcf2cf3bc9a0dd3e1bd6caa/src/cmds/rust/cargo_cmd.rs#L224) 识别成功行、失败区、汇总行和编译错误，[块过滤器](https://github.com/rtk-ai/rtk/blob/a73d9bb7546d175c1fcf2cf3bc9a0dd3e1bd6caa/src/core/stream.rs#L91) 输出失败块。 | 借鉴分区和回退。Holt 的本地前台执行在进程结束后依次交付两个流，不能假定输出交错顺序与 RTK 一样。首版保留每个套件原始汇总行，先不跨套件合并。 |
| [Guard](https://github.com/rtk-ai/rtk/blob/a73d9bb7546d175c1fcf2cf3bc9a0dd3e1bd6caa/src/core/guard.rs#L27) 对比估算成本，[Runner](https://github.com/rtk-ai/rtk/blob/a73d9bb7546d175c1fcf2cf3bc9a0dd3e1bd6caa/src/core/runner.rs#L619) 延续进程退出码。[Tee](https://github.com/rtk-ai/rtk/blob/a73d9bb7546d175c1fcf2cf3bc9a0dd3e1bd6caa/src/core/tee.rs#L31) 能否恢复取决于大小、成功状态和配置。 | 比较包含提示和路径的完整候选结果，基线用 Holt 当前返回值。原文访问路径不可用时放弃折叠，尤其注意成功但用户要查具体用例名的情况。 |
| [Git Diff](https://github.com/rtk-ai/rtk/blob/a73d9bb7546d175c1fcf2cf3bc9a0dd3e1bd6caa/src/cmds/git/git_cmd.rs#L316) 区分统计、补丁与特殊参数，[补丁压缩](https://github.com/rtk-ai/rtk/blob/a73d9bb7546d175c1fcf2cf3bc9a0dd3e1bd6caa/src/cmds/git/git_cmd.rs#L1365) 为变更和上下文分配不同空间。[声明式过滤](https://github.com/rtk-ai/rtk/blob/a73d9bb7546d175c1fcf2cf3bc9a0dd3e1bd6caa/src/core/toml_filter.rs#L674) 支持多种逐行规则。 | 不照搬命令代理或全局正则。Git 补丁可能用于审查或实际应用，重复日志也可能表示重试次数。分场景立项，保持当前 shell、参数、审批和变更追踪不动。 |

## 设计阶段的四次离线回放（模拟路径）

在同一工作树用 `cargo test --locked --offline -p holt-core --lib` 单独捕获 stdout 和 stderr。当前进程的 HTTP 代理使 [ALL_PROXY 回退用例](../crates/core/src/ai/utils/node_http_proxy.rs#L224) 失败，[解析顺序](../crates/core/src/ai/utils/node_http_proxy.rs#L98) 优先查协议代理。仅在另一条离线测试命令中用 `env -u HTTP_PROXY -u http_proxy` 隔离该影响。用例和仓库配置未改动。

四份样本均为 ASCII，未达到现有截断阈值。按 Holt 顺序拼接 stdout 和 stderr，非零退出再追加两个换行和 `Command exited with code 101`。只在单套件 stdout 首个测试列表内匹配完整的 `test … ... ok` 行，核对通过数，至少 10 行才在首个命中位置替换为一行计数和模拟日志路径。其余内容逐字保留。10 是实验参数。路径用 `/tmp/bash-tmp-<36 位 UUID>.log` 占位，未实际验证日志回读。

| 样本 | 退出码 | 当前结果 / 字节 | 候选 / 字节 | 缩短 | 单条 Token 估算 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 隔离代理，115 通过 | 0 | 10,498 | 405 | 96.1% | 2,625 → 102 |
| 继承代理，114 通过、1 失败 | 101 | 11,063 | 1,058 | 90.4% | 2,766 → 265 |
| 追加过滤词 `respects_no_proxy_exclusions` | 0 | 376 | 376 | 0% | 94 → 94 |
| 追加过滤词 `holt_context_no_such_test`，零执行 | 0 | 301 | 301 | 0% | 76 → 76 |

按 [Context Usage 的纯文本估算](../crates/core/src/ai/utils/estimate.rs#L38) 对 UTF-16 长度除以 4 向上取整。计数包含模拟提示，不含工具定义和其他消息。重跑时耗时、路径和线程 ID 会改变长度。实验仅重建工具结果文本，没有调用模型、测量账单或运行完整 Agent。

**失败样本的关键证据**（从 0 开始计字节）。`panicked at` 从 10,419 移至 414，`left:` 从 10,517 移至 512，汇总从 10,691 移至 686，退出码从 11,035 移至 1,030。折叠后这四处能一起进入旧结果的摘要输入。若只在请求发送时改写正文，摘要仍读旧 History，上述收益不会自动发生。

**反例**：同一次全量测试，用户可能要求确认某项回归测试确实跑过。折叠后的通过总数无法证明指定用例执行过。零匹配也返回 0，不能只看退出码。必须让模型明确知道省略了什么，并测试它能否找回具体用例。

## 实验计划与停止条件

1. **先扩充离线样本。** 覆盖多套件、ignored、filtered、编译失败、带换行的断言、伪造成功行的用户日志、超长单行、非 ASCII、超时、取消和日志写入失败。增加 50 KiB、2,000 行、单流 2 MiB 两侧的边界样本。对每例同时检查当轮正文、旧结果进入摘要区后的片段、回读内容。
2. **限制触发范围。** Cargo 测试只识别简单的前台命令和完整、计数一致的单套件文本。管道、重定向、复合命令、指定用例、`--list`、`--nocapture`、自定义格式、无法可靠划分的文本和已截断结果走原路径。保留失败块、忽略原因、警告、stderr 和退出状态。移除通过行之前须确认原文可读，限定存取范围、过期和清理规则。不为统计另存用户正文。
3. **接入位置已验证。** 在 Engine 的 after_tool_call 钩子中处理同一次调用的结果，保留 is_error。按调用 ID 暂存原文，ToolExecutionEnd 将其交给工具卡。运行中序列、History、恢复和摘要使用同一模型文本。写入或校验失败时回退。
4. **做任务对照。** 复用 [holt-runner](../apps/holt-runner/src/main.rs) 及 [现有评测的独立目录、重复运行和 check.sh](../scripts/crash-eval/README.md)，关闭崩溃注入。固定模型版本、推理档位、起始提交和提示词，随机交替执行原版和候选版。每题每组先跑 5 次筛查，不能把小样本平局当作无退化证明。
5. **验收以事实为准。** 独立检查修复是否通过、指定用例是否真的执行、零执行是否被误报、跨压缩后用户约束是否仍满足。记录同一命令重跑、回读次数、耗时、输入输出及缓存用量、压缩次数。按任务分别报告结果。出现可复现的诊断丢失、错误成功声明、状态改变或原文不可恢复，停用该规则。正确性无明显退化且端到端收益能重复观察到，才考虑扩大范围。证据不足就维持默认行为。

后续单独测试 Compaction 的证据保留。避免同时改变多个因素。Side Chat、Fork 与跨 Harness 委派不依赖这次实验落地。
