# Chat Controls 产品需求文档

## 1. 背景

当前已创建 Chat 的右上角分别存在 Goal / Plan / Provider 状态卡片和 Todo capsule，实时状态的展示形式分散且不统一。

本次新增轻量的 **Chat Controls**：用 Titlebar 的单一图标入口打开当前 Chat 的真实状态，并提供少量属于这些状态的直接操作。面板以摘要列表为主，不承担表单编辑、项目配置或完整工作流管理。

## 2. 产品定义

> Chat Controls 是已创建 Chat 的状态摘要与轻量控制面板：Titlebar 图标入口常驻，面板可展开或关闭；内容随当前 Chat 的真实状态变化。

核心原则：

- 展示真实状态，不生成 Next step 或行动建议。
- 面板只包含 Mode、Goal、Todo、Changes、Background。
- 操作仅限于现有对象的直接动作：退出 Mode、Pause / Resume / Stop Goal、打开 working tree diff、停止 / 删除 Background 条目。
- Todo 和 Branch 只读。
- 输入和编辑继续由原有界面承担：Goal 通过 Composer `/goal <objective>` 创建，分支操作通过 Composer picker 完成。
- 关闭面板只改变可见性，不暂停 Goal、取消 Turn、改变 Mode 或清除 Todo。
- 查看 Changes 不调用 model、不生成 review、不启动 Turn。

## 3. 目标

- 用 Titlebar 右侧的单一图标入口承载 Mode、Goal、Todo 和 Changes。
- 面板默认关闭时只显示 Titlebar 图标，实时状态在打开的面板中展示。
- 移除原右上角独立状态卡片和 Todo capsule，保留 Transcript 历史。
- 提供当前分支与 working tree 变更摘要，并在右侧边栏打开真实 diff。
- 将当前 Chat 的 Background processes / live workflows 迁入同一面板，保留现有停止、删除和 workflow 二次确认，移除独立弹窗。
- Goal 的 Pause / Resume / Stop 使用统一 engine 路径，不出现 Active 无工作、pending 被显示为 Working或旧 verifier 污染新 Goal。

## 4. 不在范围内

- 不在新 Chat 画布显示 Chat Controls，不展示或编辑新 Chat Mode draft。
- 不提供 Goal 创建 / 编辑表单、目标输入框、Create 按钮或 Edit 按钮。
- 不提供 Goal Save paused；创建只有 Composer `/goal <objective>` 的启动语义。
- 不在 Chat Controls 中切换或创建分支，不提供 Commit、Push 或 staging。
- 不增加 Environment section，不展示目录管理，不迁移或删除 Titlebar 外部应用打开器。
- 不展示 PR、checks 或 CI 日志，不接入 GitHub CLI，不改造现有 PR badge 占位链路或其设置。
- 不提供 Fix CI、模型代码审查或根据 Changes 自动启动 Turn。
- 不增加 Composer Action、Next step 或推荐操作。
- 不允许手动新增、编辑、勾选、删除或排序 Todo。
- 不新增子智能体、来源 / 工具或添加来源 section。
- Background 只迁移现有 UI，不新增日志查看器、进程类型、engine 语义或 RPC。
- 不删除或改写 Transcript 中已有的 Goal loop、verdict 和 TodoCard。

## 5. 入口与面板行为

### 5.1 Titlebar 图标入口与关闭态

- 入口是 Titlebar 右侧的一个 TUNING icon button，位于外部应用 opener 之后、终端 toggle 之前。
- 入口仅在已创建 Chat 的页面常驻；新 Chat 画布或没有选中 Chat 时不显示。
- 点击图标切换面板展开状态，从图标下方打开非模态面板；面板实际可见时按钮显示 active 状态。
- 关闭时只显示该图标，不在对话列渲染任何 Chat Controls 表面，不拼接 Mode / Goal / Todo 文字或实时摘要，也不显示 Goal blocked badge。
- 展开偏好按设备保存，跨 Chat 和重启保留；无保存值时默认关闭。
- 只有用户显式打开 / 关闭会更新该偏好。
- Chat 切换只替换内容，不改变展开状态。
- 用户关闭后，状态更新不得自动重新打开面板。

### 5.2 面板布局

- 使用从 Titlebar 图标下方打开、锚定当前对话列右上角的非模态浮层。
- 面板可见时，Transcript 与 Composer 整体让出面板所占的宽度（向左收窄），不被面板遮挡；面板关闭或临时避让后恢复。
- 让出与恢复带过渡动画，不瞬间跳变；reduced motion 下直接到位。切换到 Chat 视图时直接按当前状态到位，不重播展开动画。
- 面板自上而下分为三区：Changes、Background、会话状态区（Mode、Goal、Todo）；区与区之间用分隔线隔开。
- Mode 无 active Mode 时隐藏；Goal 无 Goal 时隐藏；Todo 无当前或最近任务时隐藏；Background 当前 Chat 没有进程或 live workflow 时隐藏。整个区没有内容时，该区连同它上方的分隔线一起隐藏，不留空白。
- 会话状态区内 Mode 在上、Goal 次之、Todo 在下。Mode 与 Goal 不会同时出现（Plan / Provider Mode 下不能创建 Goal），Todo 可以与其中任一同时出现，因此该区最多叠放两段。
- 长 Goal 文本、长分支名和大量 Todo 不得撑破面板。
- 长 Todo 默认显示当前任务与前 5 项，可展开完整列表。
- 面板默认最大宽度为 280px，并受当前对话列可用宽度约束（空间不足时先收窄，再临时隐藏），不得越过左右侧栏或破坏 Chat 最小宽度。
- 面板没有标题栏，也没有关闭按钮或收起 chevron；打开和关闭都只使用同一个 Titlebar 图标。
- 内容超高时面板内部滚动；点击外部不自动关闭。

### 5.3 与右侧 diff 的关系

- 右侧边栏以普通 docked 分栏打开时，Chat Controls 保持用户选择的展开状态。
- 全宽接管或宽度不足时，可以临时隐藏面板，仅保留 Titlebar 图标入口。
- trigger 的 active / highlight 与面板实际可见性一致；临时避让隐藏面板时不得继续显示 active。
- 临时避让不得修改设备保存的展开偏好，也不得在之后覆盖用户主动关闭的选择。
- 打开 diff 不等于 Pause、Stop 或任何其他 Goal / Turn 操作。

## 6. 功能需求

### 6.1 Mode

- 仅在当前 Chat 的 Plan / Provider Mode active 时显示。
- 展示 Mode 名称、状态和说明。
- 提供现有退出操作，调用现有 Mode RPC。
- 退出后的权限恢复、pending card 结算和后续 Turn 行为保持现有契约。
- 没有 active Mode 时隐藏整个 section。
- 新 Chat 的 `/plan`、`/provider` draft 继续只由 Composer 处理，不进入 Chat Controls。

### 6.2 Goal

#### 展示与操作

- 仅在当前 Chat 存在 Goal 时显示；无 Goal 时隐藏整个 section。
- 只读展示目标文本、verifier 名称、steps 验证进度、状态、当前阶段、迭代信息和最近 verdict / reason。
- 不提供目标输入框、Create、Edit、Save paused 或任何原地修改目标的操作。
- 只提供 Pause / Resume / Stop。
- Goal 完成或 Stop 后，section 隐藏；之后只能由 Composer `/goal <objective>` 创建新 Goal。

#### generation 与真实阶段

- 创建、Pause、Resume 产生新 generation；Stop / ClearGoal 使 generation 失效。
- queue item、Turn admission 和 verifier 携带 generation；需要跨重启保留的 generation 状态必须持久化。
- 旧 generation 的 Turn settle 不得校验当前 Goal或排入 continuation。
- verifier 返回时再次检查 generation 匹配且 Goal 仍为 Active；过期、已暂停或已停止的结果直接丢弃。
- 旧结果不得修改当前或新建 Goal 的 counters、status、name、steps、lastReason，也不得清除新 Goal或排入 continuation。
- Pause 后即使随后 Resume，Pause 前的 verifier 也因 generation 改变而失效。

界面阶段由当前 generation 的真实状态派生：

- Starting：首个 Goal Run 位于 queue head、没有更早工作且 admission 正在进行。
- Queued：当前 generation 的 Goal work pending，但尚未运行。
- Working：当前 generation 的 Turn 正在运行。
- Checking：当前 generation 的 verifier 正在运行。
- Stopping：Pause / Stop 已请求中断，关联 Turn 尚未 settle 或 verifier 尚未退出。
- Paused / Blocked / AwaitingAnswer：按真实引擎状态显示。

没有 queue frame、只有 pending goal item 或只有普通 Turn 时不得伪造 Working。Active 必须对应当前 generation 的 running / pending Goal work 或 verifier。

#### Composer 创建

- Goal 只能通过 Composer `/goal <objective>` 创建；Chat Controls 不调用 CreateGoal。
- 目标文本去除首尾空白后不能为空，最大 4,000 字符。
- `/goal <objective>` 使用 start-only 的原子 engine 创建操作：写入 Active Goal，并将包含目标文本和 Goal marker 的首个可见 Run 入队、推进 queue。
- Slash 不得继续沿用先 SetGoal、后 QueueCommand 的两步 UI 调用。
- queue paused 时返回 QueuePaused，不写 Goal、不入队。
- 已有其他 Turn 时创建不清除或中断它，首个 Goal Run 显示 Queued；旧 Turn 不得校验新 Goal。
- Goal 写入和首轮入队任一部分失败都不得留下 Active 且无首轮的 Goal；Composer 显示真实错误。
- 保留 Plan / Provider / routine run 的互斥校验。

#### 修改目标

- 不提供 Goal Edit 或原地替换。
- 修改目标时先 Stop，再由 Composer 发送新的 `/goal <objective>`。
- 新 Goal 使用新 generation；旧 Turn settle 和旧 verifier 迟到结果不得影响新 Goal。

#### Pause / Resume / Stop

- **Pause**：更换 generation、取消 verifier、清除 pending continuations，并请求中断当前 Turn；Turn / verifier 收尾前显示 Stopping、禁用 Resume，收尾后显示 Paused。
- **Resume**：仅对 Paused / Blocked 开放；普通消息不会隐式恢复 Paused 或 Blocked。
- **Stop**：二次确认后通过统一 engine 操作执行 ClearGoal + interrupt，使 generation 失效、清除 Goal并中断当前 Turn；保留 Transcript，完成后没有 Resume。
- 面板 Pause / Stop 分别与 `/goal pause`、`/goal off` 共用统一 engine 中断协调路径，不能由 UI 无序并发发送独立 RPC。
- Resume 先检查 queue：queue paused 时返回 QueuePaused，不修改 Goal、不重复入队，也不擅自 Continue queue。
- Resume 更换 generation并重置迭代 / no-progress / eval-failure；新 generation 没有工作时必须成功排入 Resume continuation。
- 旧 generation 残留 work 不得作为恢复成功依据；入队失败保持原 Paused / Blocked 状态。
- 只有当前 generation 的 Goal work 真实 running / pending，或 verifier 正在运行时，才能显示 Active。

### 6.3 Todo

- 展示当前 Turn 的只读任务列表；Turn 结束后保留最近一份非空列表，直到下一条用户 / Goal continuation 消息进入 Transcript。
- 上述记录边界可能早于下一个 Turn admission（例如 queue paused）；新记录尚未写入任务时隐藏 section，不展示旧列表。
- Rewind / EditLastMessage 后跟随 Transcript 快照即时更新或隐藏。
- 状态覆盖 pending、in progress、done、cancelled 和兼容历史记录的 unknown。
- 完成数为 `done / (total - cancelled)`；cancelled 单独标注，Unknown 计入有效任务但不算完成。
- 全部 cancelled 时显示 All cancelled，不显示 0/0。
- `todo` 工具更新实时刷新；面板关闭不修改或清除任务。
- 不提供手动编辑、勾选、排序或单独 dismiss。
- 移除独立 Todo capsule，其只读列表由 Chat Controls 面板的 Todo section 承担；关闭时不显示 Todo 摘要。

### 6.4 Changes

显示当前 Chat 工作目录的只读摘要：

- 当前真实分支；Detached HEAD 显示 Detached 状态和 short SHA。
- 变更文件数、additions、deletions 和 truncated 状态，直接来自现有 CheckoutDiff / WatchCheckoutDiffs。
- Branch 不提供切换或创建操作；这些能力继续由 Composer picker 承担。

点击 Changes：

- 打开或激活右侧 working tree diff，范围为当前 chat.cwd 的 HEAD → index → workdir，包含 untracked 文件。
- 每个 `panel key` 复用一个 canonical working-tree Diff tab。点击时将它切回 working-tree 视图并激活，首次点击或标签已关闭时才创建。同一 Chat 的 checkout 改变后，该标签显示当前 checkout 的 diff。
- 不得重瞄 History / Commit 的独立 pinned diff tab，也不改变通用 `+` 菜单的多 Diff panel 行为。
- 不调用 model、不生成 review、不启动 Turn、不改变 Composer 草稿。
- 无未提交变更时显示真实 clean 状态，仍可打开右侧空 diff。

非 Git 或目录不可访问：

- 显示明确的非 Git / 不可用状态。
- 不渲染 Changes 点击入口，不启动 diff watch，不创建会一直 Preparing 的右侧 Diff tab。

### 6.5 Background

- 将当前 Chat 的 Background processes 和 live workflow runs 合并展示在 Background section；没有条目时隐藏。
- 保留现有列表顺序、running 状态、运行中数量、命令 / workflow 名称、pid / agents / tokens、运行时间、exit code 和失败样式。
- 普通运行中进程只提供 Stop，调用现有 KillBackgroundProcess；kill 后条目仍保留，直到退出后由用户删除。
- 已退出进程只提供 Remove，调用现有 RemoveBackgroundProcess；运行中条目不可删除。
- live workflow 的 Stop 沿用现有 StopWorkflow 和两次点击确认窗口，不得改走 KillBackgroundProcess。
- Chat 切换只显示新 Chat 的条目；关闭面板不停止、删除或隐藏任何后台工作。
- 替代路径验收后移除 Titlebar 的 Background 图标与原弹窗，不保留重复入口。
- 不新增日志查看器；现有 bounded log 和 SubscribeBackgroundProcess 契约不因本迁移改变。

## 7. 旧 UI 与既有入口

- 新 Mode / Goal / Todo 替代路径通过验收后，移除原右上角 state card 和独立 Todo capsule。
- Background 替代路径通过验收后，移除 Titlebar 原 Background 图标与弹窗；进程 registry、watch、workflow 状态和所有 engine 行为保持不变。
- 保留 Transcript 的 Goal loop、verdict 和 TodoCard。
- 保留 Titlebar 外部应用打开器，不改变其位置、状态或应用偏好。
- 保留 Composer branch picker 的 SwitchRef / CreateBranch 和 New worktree base 选择，不在 Control 复制。
- 保留现有 Composer / Sidebar PR badge 占位及设置原状；本需求不消费或改造它们。
- 同步更新 `todo` 工具提示词，去掉对独立悬浮 capsule 的绑定，改为描述 Chat Controls 面板中的只读任务列表。
- Composer 不增加 Action 区域，也不因 Chat Controls 的查看操作改变草稿。

## 8. 异常与边界场景

- 长分支名、长 Goal 文本和大量 Todo 不得撑破面板。
- 小窗口、双侧边栏和右侧 takeover 下保持 Chat 最小宽度，临时避让不写持久化偏好。
- Chat 切换后不得显示上一个 Chat 的 Goal / Todo / Changes / Background。
- 关闭 Chat Controls 不影响任何 Background process / workflow 的运行、退出、删除或通知。
- 工作目录消失或变为非 Git 时，只禁用 Changes 入口；Mode / Goal / Todo 继续可用。
- 所有异步状态更新在视图卸载和 Chat 切换时可取消，不更新已卸载视图。
- 暗色、亮色和 reduced motion 下均可读、可操作。

## 9. 验收标准

1. Chat Controls 仅在已创建 Chat 中出现；新 Chat 画布没有入口或 Mode draft section。
2. 展开偏好跨 Chat 和重启保留，只有显式开关可以修改；状态更新不会自动打开用户关闭的面板。
3. 默认关闭时只显示 Titlebar TUNING 图标，入口位于外部应用 opener 之后、终端 toggle 之前；不在对话列显示文字摘要或 Goal blocked 关闭态提示。
4. 面板自上而下分三区：Changes、Background、会话状态区（Mode、Goal、Todo），区之间有分隔线，无对应内容时隐藏 section 或整区；默认最大宽度 280px，长文本、长 Todo 和窄窗口按规定降级；面板不遮挡 Transcript 与 Composer；面板内没有关闭按钮，Titlebar 图标同时负责打开和关闭。
5. 原 state card 和独立 Todo capsule 不再出现；Titlebar opener、Composer branch picker、现有 PR badge 占位和 Transcript 历史保持不变。
6. Changes 正确显示当前分支和 working tree 统计，点击后打开或重瞄 canonical working-tree diff，不影响 History / Commit tabs，不产生 model 请求、新 Turn 或 Composer 草稿变化。
7. Detached HEAD、clean、非 Git、目录不可访问和大 diff 都有明确状态；非 Git 不提供可点击 Changes。
8. Plan / Provider Mode 的状态和退出操作完整迁移，原有模式语义不变；新 Chat draft 不进入 Control。
9. `/goal <objective>` 通过 start-only 原子操作真实入队；queue paused 时不写 Goal。Chat Controls 不得出现目标输入框、Create、Edit、Save paused 或 Goal section 空占位。
10. 创建、Pause、Resume 正确更换 generation，Stop 使其失效；旧 Turn settle 和旧 verifier 迟到结果不得校验、修改、清除当前或新建 Goal，也不得排入 continuation。
11. Goal section 只读且仅提供 Pause / Resume / Stop；Pause / Stop 中断当前 Turn，Stopping 覆盖收尾；Resume 仅对 Paused / Blocked 开放，queue paused 或入队失败不得假 Active，Stop 后没有 Resume。
12. Todo 只读并随 Transcript 更新；Rewind / Edit、长列表、cancelled、Unknown、全 cancelled 和 queue paused 的记录边界均按规定显示。
13. Background 展示当前 Chat 的进程和 live workflows，保留现有状态与顺序；普通进程 Stop / Remove、workflow 二次确认 Stop 均调用正确 RPC，运行中不可删除，kill 不删除条目，关闭面板不影响工作，原 Titlebar 图标和弹窗不再出现。

## 10. 验证要求

实现必须包含以下验证，不能只依赖手动查看 UI：

- UI 测试：真实 Titlebar trigger 的位置与 Chat 范围、通过 trigger 打开 / 关闭面板、展开偏好、临时避让不覆写偏好、Chat 切换和旧卡片移除。
- Mode 测试：active Plan / Provider 展示与退出，新 Chat draft 不进入 Control。
- Goal engine 测试：Composer 原子创建、QueuePaused、部分失败回滚、已有 Turn 时 Queued、真实 Starting / Queued / Working / Checking / Stopping、generation 与重启隔离、Pause / Resume / Stop、queue paused 和 enqueue 失败。
- Goal UI 回归：任何状态下都没有目标输入框、Create、Edit、Save paused 或 WaitingForPreviousRound；Stop 需要确认并保留历史。
- Todo 测试：实时更新、记录边界、Rewind / Edit、cancelled / Unknown / 全 cancelled、长列表和只读约束。
- Changes 测试：真实 working tree 统计、canonical tab 复用、History / Commit 不受影响、非 Git 不创建 Diff、无 provider 请求或新 Turn。
- Background UI 测试：进程 / workflow 列表、running 数量、普通 Stop / Remove、workflow 二次确认、kill 后保留、Chat 切换、关闭面板无业务影响，以及旧弹窗移除。
- 渲染测试：暗色 / 亮色、长文本、大量 Todo、小窗口、双侧边栏和 reduced motion。
- 更新 goals-routines、modes、toolset-mechanics、workspace-git 和 shell 相关 subsystem 文档；generation 或统一中断涉及的跨模块 / 序列化决策按规则追加 DECISION。
