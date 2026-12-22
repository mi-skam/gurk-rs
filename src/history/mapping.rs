//! Backup references follow their definitions. Keep only the indexes and pending channels.
use std::collections::HashMap;

use anyhow::{Result, ensure};
use libsignal_message_backup::proto::backup as pb;
use presage::libsignal_service::protocol::ServiceId;
use uuid::Uuid;

use crate::data::{Channel, ChannelId, GroupData, Message, TypingSet};
use crate::signal::GroupMasterKeyBytes;

pub(super) enum Record {
    Channel(Channel),
    Message(ChannelId, Message),
    Skipped,
}

pub(super) struct Mapper {
    own_id: Uuid,
    recipients: HashMap<u64, Option<Box<Channel>>>,
    authors: HashMap<u64, Uuid>,
    chats: HashMap<u64, Option<ChannelId>>,
    remaining_bytes: usize,
}

// Bound both index cardinality and variable-sized names and membership lists.
const MAX_ENTRIES: usize = 250_000;
const SENT_MS: std::ops::Range<u64> = 946_684_800_000..4_102_444_800_000; // libsignal 2000..2100

impl Mapper {
    pub(super) fn new(own_id: Uuid) -> Self {
        Self {
            own_id,
            recipients: HashMap::new(),
            authors: HashMap::new(),
            chats: HashMap::new(),
            remaining_bytes: 64 * 1024 * 1024,
        }
    }

    pub(super) fn push(&mut self, frame: pb::Frame) -> Result<Option<Record>> {
        use pb::frame::Item;
        match frame.item {
            Some(Item::Recipient(recipient)) => {
                let id = recipient.id;
                ensure!(
                    self.recipients.len() < MAX_ENTRIES,
                    "too many history recipients"
                );
                ensure!(
                    !self.recipients.contains_key(&id),
                    "duplicate history recipient"
                );
                let channel = recipient.destination.and_then(|d| channel(d, self.own_id));
                if let Some(c) = &channel {
                    let members = c.group_data.as_ref().map_or(0, |g| g.members.capacity());
                    let bytes = c.name.capacity() + members * size_of::<Uuid>();
                    ensure!(bytes <= self.remaining_bytes, "history metadata too large");
                    self.remaining_bytes -= bytes;
                    if let ChannelId::User(aci) = c.id {
                        self.authors.insert(id, aci);
                    }
                }
                self.recipients.insert(id, channel.map(Box::new));
                Ok(None)
            }
            Some(Item::Chat(chat)) => {
                ensure!(self.chats.len() < MAX_ENTRIES, "too many history chats");
                ensure!(!self.chats.contains_key(&chat.id), "duplicate history chat");
                let pending = self
                    .recipients
                    .get_mut(&chat.recipientId)
                    .and_then(Option::take);
                self.chats.insert(chat.id, pending.as_ref().map(|c| c.id));
                let Some(mut c) = pending else {
                    return Ok(None);
                };
                if let Some(ms) = chat.expirationTimerMs {
                    ensure!(ms % 1000 == 0, "invalid history timer");
                    let seconds = u32::try_from(ms / 1000)
                        .map_err(|_| anyhow::anyhow!("invalid history timer"))?;
                    c.expire_timer = (seconds != 0).then_some(seconds);
                }
                // Gurk has no timed unmute, so preserve only indefinite mutes.
                c.muted = chat.muteUntilMs == Some(i64::MAX as u64);
                Ok(Some(Record::Channel(*c)))
            }
            Some(Item::ChatItem(item)) => Ok(Some(self.message(item).unwrap_or(Record::Skipped))),
            _ => Ok(None),
        }
    }

    fn author(&self, chat: ChannelId, id: u64) -> Option<Uuid> {
        let author = *self.authors.get(&id)?;
        // Former group members can legitimately appear in history.
        if let ChannelId::User(peer) = chat
            && author != peer
            && author != self.own_id
        {
            return None;
        }
        Some(author)
    }

    fn message(&self, item: pb::ChatItem) -> Option<Record> {
        use pb::chat_item::{DirectionalDetails, Item};
        if !SENT_MS.contains(&item.dateSent)
            || item.expireStartDate.is_some()
            || item.expiresInMs.is_some()
        {
            return None;
        }
        let chat = (*self.chats.get(&item.chatId)?)?;
        let author = self.author(chat, item.authorId)?;
        match item.directionalDetails? {
            DirectionalDetails::Incoming(_) if author != self.own_id => {}
            DirectionalDetails::Outgoing(_) if author == self.own_id => {}
            _ => return None,
        }
        // Never descend into revisions, including those of deleted messages.
        if matches!(item.item, Some(Item::RemoteDeletedMessage(_))) {
            let mut tombstone = Message::new(author, None, [], item.dateSent, vec![]);
            tombstone.deleted = true;
            return Some(Record::Message(chat, tombstone));
        }
        let Item::StandardMessage(standard) = item.item? else {
            return None;
        };
        let mut body = standard
            .text
            .into_option()
            .map(|t| t.body)
            .unwrap_or_default();
        for attachment in standard.attachments {
            if let Some(caption) = attachment.pointer.into_option().and_then(|p| p.caption)
                && !caption.trim().is_empty()
                && caption != body
            {
                if !body.is_empty() {
                    body.push('\n');
                }
                body.push_str(&caption);
            }
        }
        if body.trim().is_empty() {
            return None;
        }
        let mut message = Message::text(author, item.dateSent, body);
        message.edited = !item.revisions.is_empty();
        // SQL resolves quotes by channel and timestamp. Never copy a quoted body
        // from the backup, since its source may have expired or been deleted.
        if let Some(q) = standard.quote.into_option()
            && q.type_.enum_value() == Ok(pb::quote::Type::NORMAL)
            && let Some(sent) = q.targetSentTimestamp.filter(|t| SENT_MS.contains(t))
            && let Some(from) = self.author(chat, q.authorId)
        {
            message.quote = Some(Box::new(Message::new(from, None, [], sent, vec![])));
        }
        for r in standard.reactions {
            if let Some(from) = self.author(chat, r.authorId)
                && !r.emoji.trim().is_empty()
            {
                message.reactions.push((from, r.emoji));
            }
        }
        Some(Record::Message(chat, message))
    }
}

fn channel(destination: pb::recipient::Destination, own_id: Uuid) -> Option<Channel> {
    use pb::group::group_attribute_blob::Content;
    use pb::recipient::Destination;

    let mut group_data = None;
    let mut expire_timer = None;
    let (id, name) = match destination {
        Destination::Self_(_) => (ChannelId::User(own_id), "Note to Self".to_owned()),
        Destination::Contact(c) => {
            let aci = Uuid::from_slice(c.aci.as_deref()?).ok()?;
            if aci.is_nil() || aci.is_max() || aci == own_id {
                return None;
            }
            let nickname = c
                .nickname
                .as_ref()
                .map(|n| format!("{} {}", n.given, n.family));
            let name = [
                nickname.unwrap_or_default(),
                format!("{} {}", c.systemGivenName, c.systemFamilyName),
                c.systemNickname,
                format!(
                    "{} {}",
                    c.profileGivenName.unwrap_or_default(),
                    c.profileFamilyName.unwrap_or_default()
                ),
                c.username.unwrap_or_default(),
            ]
            .into_iter()
            .find(|s| !s.trim().is_empty())
            .map(|s| s.trim().to_owned())
            .unwrap_or_else(|| aci.to_string());
            (ChannelId::User(aci), name)
        }
        Destination::Group(g) => {
            let master_key_bytes: GroupMasterKeyBytes = g.masterKey.try_into().ok()?;
            let snapshot = g.snapshot.into_option()?;
            let id = ChannelId::from_master_key_bytes(master_key_bytes).ok()?;
            let name = match snapshot.title.into_option().and_then(|b| b.content) {
                Some(Content::Title(title)) if !title.trim().is_empty() => title,
                _ => "Group".to_owned(),
            };
            expire_timer = match snapshot
                .disappearingMessagesTimer
                .into_option()
                .and_then(|b| b.content)
            {
                Some(Content::DisappearingMessagesDuration(s)) => (s != 0).then_some(s),
                None => None,
                _ => return None,
            };
            let mut members = Vec::with_capacity(snapshot.members.len());
            for member in snapshot.members {
                let ServiceId::Aci(aci) = ServiceId::parse_from_service_id_binary(&member.userId)?
                else {
                    return None;
                };
                let uuid = Uuid::from(aci);
                if uuid.is_nil() || uuid.is_max() {
                    return None;
                }
                members.push(uuid);
            }
            group_data = Some(GroupData {
                master_key_bytes,
                members,
                revision: snapshot.version,
            });
            (id, name)
        }
        _ => return None,
    };
    Some(Channel {
        id,
        name,
        typing: TypingSet::new(group_data.is_some()),
        group_data,
        unread_messages: 0,
        muted: false,
        expire_timer,
    })
}
