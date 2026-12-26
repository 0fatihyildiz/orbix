//! In-memory inboxes for agent-to-agent messaging (`agent.send`, `agent.inbox`).
//!
//! Pure state: one bounded inbox per agent terminal (keyed by terminal id) plus a
//! single inbox for the human (`user`). No runtimes, no PTYs.

use std::collections::{HashMap, VecDeque};

use crate::api::schema::AgentMessage;

/// Oldest messages are dropped first once an inbox holds this many.
pub(crate) const AGENT_INBOX_CAPACITY: usize = 200;
/// Identity and inbox key of a caller that is not an agent.
pub(crate) const USER_IDENTITY: &str = "user";
pub(crate) const USER_INBOX_KEY: &str = USER_IDENTITY;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct AgentInbox {
    messages: VecDeque<AgentMessage>,
}

impl AgentInbox {
    pub(crate) fn messages(&self) -> Vec<AgentMessage> {
        self.messages.iter().cloned().collect()
    }

    pub(crate) fn unread(&self) -> usize {
        self.messages.iter().filter(|message| !message.read).count()
    }

    /// Unread messages, oldest first, reported as read.
    pub(crate) fn take_unread(&mut self) -> Vec<AgentMessage> {
        let mut unread = Vec::new();
        for message in &mut self.messages {
            if !message.read {
                message.read = true;
                unread.push(message.clone());
            }
        }
        unread
    }

    pub(crate) fn mark_injected(&mut self, id: &str) {
        if let Some(message) = self.messages.iter_mut().find(|message| message.id == id) {
            message.injected = true;
        }
    }

    fn push(&mut self, message: AgentMessage) {
        if self.messages.len() >= AGENT_INBOX_CAPACITY {
            self.messages.pop_front();
        }
        self.messages.push_back(message);
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct AgentInboxes {
    inboxes: HashMap<String, AgentInbox>,
    next_message_id: u64,
}

impl AgentInboxes {
    /// Stores a message for `key` and returns the stored copy with its server-assigned id.
    pub(crate) fn push(
        &mut self,
        key: &str,
        from: String,
        to: String,
        body: String,
        ts: u64,
        injected: bool,
    ) -> AgentMessage {
        self.next_message_id += 1;
        let message = AgentMessage {
            id: format!("m{}", self.next_message_id),
            from,
            to,
            body,
            ts,
            injected,
            read: false,
        };
        self.inboxes
            .entry(key.to_owned())
            .or_default()
            .push(message.clone());
        message
    }

    pub(crate) fn mark_injected(&mut self, key: &str, id: &str) {
        if let Some(inbox) = self.inboxes.get_mut(key) {
            inbox.mark_injected(id);
        }
    }

    pub(crate) fn get(&self, key: &str) -> Option<&AgentInbox> {
        self.inboxes.get(key)
    }

    pub(crate) fn inbox_mut(&mut self, key: &str) -> Option<&mut AgentInbox> {
        self.inboxes.get_mut(key)
    }

    pub(crate) fn remove(&mut self, key: &str) {
        self.inboxes.remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push(inboxes: &mut AgentInboxes, key: &str, body: &str) -> AgentMessage {
        inboxes.push(key, "lead".into(), "worker".into(), body.into(), 1, false)
    }

    #[test]
    fn inboxes_are_bounded_and_keep_the_newest_messages() {
        let mut inboxes = AgentInboxes::default();
        for index in 0..(AGENT_INBOX_CAPACITY + 3) {
            push(&mut inboxes, "term", &format!("m{index}"));
        }
        let inbox = inboxes.get("term").unwrap();
        assert_eq!(inbox.messages().len(), AGENT_INBOX_CAPACITY);
        assert_eq!(inbox.messages()[0].body, "m3");
        assert_eq!(inbox.messages().last().unwrap().body, "m202");
    }

    #[test]
    fn unread_listing_marks_read_and_all_keeps_history() {
        let mut inboxes = AgentInboxes::default();
        let first = push(&mut inboxes, "term", "one");
        push(&mut inboxes, "term", "two");
        push(&mut inboxes, "user", "for the human");
        let inbox = inboxes.inbox_mut("term").unwrap();
        assert_eq!(inbox.unread(), 2);
        let unread = inbox.take_unread();
        assert_eq!(
            unread.iter().map(|m| m.body.as_str()).collect::<Vec<_>>(),
            ["one", "two"]
        );
        assert!(unread.iter().all(|m| m.read));
        assert_eq!(inbox.unread(), 0);
        assert_eq!(inbox.messages().len(), 2, "--all keeps read messages");
        assert_eq!(first.id, "m1");
        assert_eq!(inboxes.get("user").unwrap().unread(), 1);
        inboxes.remove("term");
        assert!(inboxes.get("term").is_none());
    }

    #[test]
    fn mark_injected_flags_only_the_named_message() {
        let mut inboxes = AgentInboxes::default();
        let first = push(&mut inboxes, "term", "one");
        push(&mut inboxes, "term", "two");
        inboxes.mark_injected("term", &first.id);
        inboxes.mark_injected("term", "m404");
        inboxes.mark_injected("missing", &first.id);
        let inbox = inboxes.get("term").unwrap();
        let injected: Vec<bool> = inbox.messages().iter().map(|m| m.injected).collect();
        assert_eq!(injected, [true, false]);
    }
}
