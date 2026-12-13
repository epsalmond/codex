//! Converts agent messages into attributed input while preserving their wake mode.

use crate::agent::types::AgentMessage;
use crate::agent::types::MessageDeliveryMode;
use crate::context::ContextualUserFragment;
use crate::context::InterAgentMessage;
use crate::context::InterAgentMessageType;
use codex_protocol::AgentPath;
use codex_protocol::protocol::InterAgentCommunication;

impl AgentMessage {
    pub(crate) fn into_communication(
        self,
        author: AgentPath,
        recipient: AgentPath,
        mode: MessageDeliveryMode,
    ) -> InterAgentCommunication {
        let (trigger_turn, message_type) = match mode {
            MessageDeliveryMode::QueueOnly => (false, InterAgentMessageType::Message),
            MessageDeliveryMode::WakeWorker => {
                (!recipient.is_root(), InterAgentMessageType::Message)
            }
            MessageDeliveryMode::TriggerTurn => (true, InterAgentMessageType::NewTask),
        };
        match self {
            Self::Encrypted(message) => InterAgentCommunication::new_encrypted(
                author,
                recipient,
                Vec::new(),
                message,
                trigger_turn,
            ),
            Self::Plaintext(message) => {
                let content = InterAgentMessage::new(
                    message_type,
                    recipient.clone(),
                    author.clone(),
                    message,
                )
                .render()
                .into_text()
                .unwrap_or_default();
                InterAgentCommunication::new(author, recipient, Vec::new(), content, trigger_turn)
            }
        }
    }

    /// Builds a subagent's `report_to_parent(answer)` reply to `recipient`, one of its ancestors.
    pub(crate) fn into_answer_communication(
        self,
        author: AgentPath,
        recipient: AgentPath,
        trigger_turn: bool,
    ) -> InterAgentCommunication {
        match self {
            Self::Encrypted(message) => InterAgentCommunication::new_encrypted(
                author,
                recipient,
                Vec::new(),
                message,
                trigger_turn,
            ),
            Self::Plaintext(message) => {
                let content = InterAgentMessage::new(
                    InterAgentMessageType::Answer,
                    recipient.clone(),
                    author.clone(),
                    message,
                )
                .render()
                .into_text()
                .unwrap_or_default();
                InterAgentCommunication::new(author, recipient, Vec::new(), content, trigger_turn)
            }
        }
    }
}
