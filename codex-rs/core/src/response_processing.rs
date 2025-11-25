use crate::codex::Session;
use crate::codex::TurnContext;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;
use tracing::warn;

/// Process streamed `ResponseItem`s from the model into the pair of:
/// - items we should record in conversation history; and
/// - `ResponseInputItem`s to send back to the model on the next turn.
pub(crate) async fn process_items(
    processed_items: Vec<crate::codex::ProcessedResponseItem>,
    sess: &Session,
    turn_context: &TurnContext,
) -> (Vec<ResponseInputItem>, Vec<ResponseItem>) {
    let mut items_to_record = Vec::<ResponseItem>::new();
    let mut responses = Vec::<ResponseInputItem>::new();
    for processed_response_item in processed_items {
        let crate::codex::ProcessedResponseItem { item, response } = processed_response_item;

        if let Some(response_item) = &response {
            responses.push(response_item.clone());
        }

        let maybe_tool_output = match &response {
            Some(ResponseInputItem::FunctionCallOutput { call_id, output }) => {
                Some(ResponseItem::FunctionCallOutput {
                    call_id: call_id.clone(),
                    output: output.clone(),
                })
            }

            Some(ResponseInputItem::CustomToolCallOutput { call_id, output }) => {
                Some(ResponseItem::CustomToolCallOutput {
                    call_id: call_id.clone(),
                    output: output.clone(),
                })
            }
            Some(ResponseInputItem::McpToolCallOutput { call_id, result }) => {
                let output = match result {
                    Ok(call_tool_result) => FunctionCallOutputPayload::from(call_tool_result),
                    Err(err) => FunctionCallOutputPayload {
                        content: err.clone(),
                        success: Some(false),
                        ..Default::default()
                    },
                };
                Some(ResponseItem::FunctionCallOutput {
                    call_id: call_id.clone(),
                    output,
                })
            }
            None => None,
            _ => {
                warn!("Unexpected response item: {item:?} with response: {response:?}");
                None
            }
        };

        items_to_record.push(item);
        if let Some(tool_output) = maybe_tool_output {
            items_to_record.push(tool_output);
        }
    }

    // Only attempt to take the lock if there is something to record.
    if !items_to_record.is_empty() {
        sess.record_conversation_items(turn_context, &items_to_record)
            .await;
    }
    (responses, items_to_record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex::ProcessedResponseItem;
    use crate::codex::make_session_and_context;
    use codex_protocol::models::ContentItem;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tool_output_is_recorded_adjacent_to_call() {
        let (session, turn_context) = make_session_and_context();

        let processed_items = vec![
            ProcessedResponseItem {
                item: ResponseItem::FunctionCall {
                    id: None,
                    name: "list_dir".to_string(),
                    arguments: "{}".to_string(),
                    call_id: "call-1".to_string(),
                },
                response: Some(ResponseInputItem::FunctionCallOutput {
                    call_id: "call-1".to_string(),
                    output: FunctionCallOutputPayload {
                        content: "ok".to_string(),
                        content_items: None,
                        success: Some(true),
                    },
                }),
            },
            ProcessedResponseItem {
                item: ResponseItem::Message {
                    id: None,
                    role: "assistant".to_string(),
                    content: vec![ContentItem::OutputText {
                        text: "done".to_string(),
                    }],
                },
                response: None,
            },
        ];

        let (responses, recorded) = process_items(processed_items, &session, &turn_context).await;

        assert_eq!(responses.len(), 1);
        assert!(matches!(
            &responses[0],
            ResponseInputItem::FunctionCallOutput { call_id, .. } if call_id == "call-1"
        ));

        assert_eq!(recorded.len(), 3);
        assert!(matches!(
            &recorded[0],
            ResponseItem::FunctionCall { call_id, .. } if call_id == "call-1"
        ));
        assert!(matches!(
            &recorded[1],
            ResponseItem::FunctionCallOutput { call_id, .. } if call_id == "call-1"
        ));
        assert!(matches!(
            &recorded[2],
            ResponseItem::Message { role, .. } if role == "assistant"
        ));
    }
}
