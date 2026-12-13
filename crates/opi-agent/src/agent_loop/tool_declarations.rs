//! Record the executable tool loadout in the canonical transcript.

use opi_ai::message::{Message, ToolDef};
use opi_ai::transcript::{SystemMessage, get_tool_state_changes, replay_tool_declarations};

use crate::message::AgentMessage;

/// Reconcile only the pending batch. Already delivered system messages
/// describe earlier calls and must remain intact.
pub(super) fn declare_tool_changes(
    history: &[AgentMessage],
    pending: &mut Vec<AgentMessage>,
    tools: &[ToolDef],
) {
    let pending_system = pending
        .iter()
        .rposition(|message| system(message).is_some());
    let previous = replay_tool_declarations(
        history.iter().filter_map(system).chain(
            pending
                .iter()
                .enumerate()
                .filter(|(index, _)| Some(*index) != pending_system)
                .filter_map(|(_, message)| system(message)),
        ),
    );
    let changes = get_tool_state_changes(&previous, tools);
    if let Some(index) = pending_system {
        let AgentMessage::Llm(Message::System(message)) = &mut pending[index] else {
            unreachable!("pending system index came from that same batch");
        };
        message.tools_added = changes.tools_added;
        message.tools_removed = changes.tools_removed;
    } else if !changes.is_empty() {
        pending.insert(
            0,
            AgentMessage::Llm(Message::System(SystemMessage {
                tools_added: changes.tools_added,
                tools_removed: changes.tools_removed,
                timestamp_ms: opi_ai::time::now_ms(),
                ..SystemMessage::default()
            })),
        );
    }
}

/// The last pending system message gets its declarations from the registry.
/// Keep its instructions and sections in the retry state.
pub(crate) fn clear_pending_tool_claims(pending: &mut [AgentMessage]) {
    if let Some(AgentMessage::Llm(Message::System(message))) = pending
        .iter_mut()
        .rev()
        .find(|message| system(message).is_some())
    {
        message.tools_added.clear();
        message.tools_removed.clear();
    }
}

fn system(message: &AgentMessage) -> Option<&SystemMessage> {
    match message {
        AgentMessage::Llm(Message::System(message)) => Some(message),
        _ => None,
    }
}
