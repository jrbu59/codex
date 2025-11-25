# Kimi Tool Call 兼容方案

本笔记记录 Codex 现有工具调用流程、Kimi API 抛出 `tool_call_id` 相关错误的原因，以及兼容思路。后续适配其他 OpenAI 协议兼容厂商时，可复用本文档作为参考。

## Codex 工具调用流程梳理

- **消息流入**：模型响应通过 `process_sse`（`codex-rs/core/src/client.rs:803`）逐条解析，将 `response.output_item.*` 事件转成 `ResponseItem` 并以流式方式送入状态机。
- **工具调用识别**：`ToolRouter::build_tool_call`（`codex-rs/core/src/tools/router.rs:60`）根据 `ResponseItem::FunctionCall`/`CustomToolCall`/`LocalShellCall` 判断是否需要执行工具，并构造 `ToolInvocation`。
- **工具执行与结果入队**：
  - `ToolRouter::dispatch_tool_call`（`codex-rs/core/src/tools/router.rs:114`）调用对应 `ToolHandler`，产出 `ToolOutput`。
  - `ToolOutput::into_response`（`codex-rs/core/src/tools/context.rs:95`）把工具执行结果封装成 `ResponseInputItem`（函数工具 → `FunctionCallOutput`，MCP → `McpToolCallOutput`，自定义工具 → `CustomToolCallOutput`）。
- **记录与回放**：`process_items`（`codex-rs/core/src/response_processing.rs:11`）负责把本轮 turn 的输出写入会话历史，同时返回需要上送模型的 `ResponseInputItem`。
  - 当前逻辑会先把模型流出的 `ResponseItem` 推入 `outputs_to_record`，再把工具响应统一追加到 `new_inputs_to_record`，最后拼接两段并写回 `ContextManager`。
- **历史整理**：`ContextManager::record_items` 与 `normalize`（`codex-rs/core/src/context_manager/history.rs:40`、`codex-rs/core/src/context_manager/normalize.rs:6`）确保每个工具调用都存在对应输出，且可被后续回放用于下一轮模型请求和审计。

## Kimi API 报错原因分析

- Kimi 的 `/v1/chat/completions` 要求：当 assistant 消息携带 `tool_calls` 时，后续 `messages` 列表必须紧随若干 `role=tool` 的响应消息，且每条响应的 `tool_call_id` 与之前的调用一一对应。
- Codex 目前写入历史的顺序是：
  1. 记录 `ResponseItem::FunctionCall`（角色视为 assistant）；
  2. 插入可能的其他输出（例如模型追加的 `ResponseItem::Message {role="assistant"}`）；
  3. 最后再把工具执行结果映射成 `ResponseItem::FunctionCallOutput` 追加到末尾。
- 在这种排列下，生成下一次请求时 `messages` 看起来像：

  ```
  assistant (tool_calls=…)
  assistant (普通文本)
  tool (tool_call_id=…)
  ```

- Kimi 会认为 `tool_call_id` 没有立即得到响应，因此直接返回 `400 Bad Request`，错误信息为“assistant message with 'tool_calls' must be followed by tool messages responding to each 'tool_call_id'”。

## 兼容方案概述

1. **保持调用-响应相邻**  
   在 `process_items` 中，工具调用的输出应当当场写回历史，顺序为：
   ```
   ResponseItem::FunctionCall(...)
   ResponseItem::FunctionCallOutput(...)
   ```
   并立即写入 `ContextManager`。这样生成请求时，`assistant`/`tool` 对保持紧邻，满足 Kimi 要求，同时仍符合 Codex “先记录 `ResponseItem` 再记录输入”的设计。

2. **保留响应收集语义**  
   仍需把 `ResponseInputItem` 收集进 `responses` 以便下一轮提交给模型。改动只影响写入历史的顺序，而非工具调用协议或上送行为。

3. **最小化侵入**  
   - 修改范围限定在 `response_processing.rs`，其它核心流程保持不动，减少未来与 upstream 的合并冲突。
   - 通过单元测试锁定序列顺序，避免后续改动回退到旧行为。

4. **易于扩展到其他供应商**  
   - 其他兼容 OpenAI Chat Completions 的厂商通常也要求工具调用后立刻跟随 `role=tool` 消息，因此该改动对多个供应商均适用。
   - 若某些供应商不强制这一顺序，保持严格顺序也不会破坏兼容性，因为 OpenAI 官方规范同样建议按此排列。

## 推荐落地步骤

1. **重构 `process_items` 顺序**  
   - 遍历 `ProcessedResponseItem` 时，将工具输出立即映射成对应的 `ResponseItem`，并按照“模型响应 → 工具输出”的顺序写入一个工作向量。
   - 遍历结束后，调用 `Session::record_conversation_items` 写入历史。

2. **补充回归测试**  
   - 在 `codex-rs/core/tests/chat_completions_payload.rs` 新增用例：构造 `FunctionCall` + 工具输出 + 后续助手消息，断言写回历史的顺序符合预期。
   - 若未来需要支持多次并行工具调用，测试中可模拟两个 `FunctionCall` 并确认输出按调用顺序插入。

3. **执行常规校验**  
   - Rust 代码改动后运行 `just fmt`、`just fix -p codex-core`。
   - 根据改动范围运行 `cargo test -p codex-core`，必要时补充端到端验证（调用 Kimi Sandbox）。

4. **同步策略提示**  
   - 由于仓库需要与上游 Codex 同步，应保持改动局限于一两个函数，避免在核心循环/状态机引入大量结构性调整。
   - 提交信息和文档需清楚描述“维持工具调用顺序”这一需求，方便未来合并冲突时快速抉择。

## 扩展适配指引

- **抽象层建议**：如日后需要针对不同供应商做细微差异，可考虑在 `ModelProviderInfo` 上增加“工具消息严格顺序”标志，但当前场景所有兼容模型都可统一按严格顺序处理，因此暂不需要额外配置。
- **并行调用注意项**：本次调整不会禁止并行调用，只要在 `process_items` 中按照接收到的顺序即时插入，就能维持自然顺序。若供应商允许并行工具调用，Codex 仍可利用现有的并行执行能力。
- **未来文档复用**：为其他厂商调研工具调用格式时，可沿用本文档结构：先厘清 SSE/工具执行路径，再核对对方 API 对 `messages` 顺序的要求，最后在 `process_items` 或相似处理环节做定制化处理。

## 结论

通过最小化调整 `process_items` 的写入顺序，即可满足 Kimi 对 `tool_calls` 紧邻响应的严格校验，同时保持 Codex 现有工具调用管线的可维护性。该方案对其他 OpenAI Chat Completions 兼容模型同样适用，并且不会干扰上游同步流程。
