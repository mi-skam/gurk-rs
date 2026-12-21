use ratatui::widgets::ListState;

use crate::data::ChannelId;
use crate::input::Input;
use crate::storage::Storage;

#[derive(Default)]
pub(crate) enum RecipientLookup {
    #[default]
    Idle,
    Pending {
        request_id: uuid::Uuid,
        // Dropping the pending state on edit or close cancels the request.
        _cancel: tokio::sync::oneshot::Sender<()>,
    },
    InvalidPhone,
    NotFound,
    Failed,
}

#[derive(Default)]
pub(crate) struct SelectChannel {
    pub is_shown: bool,
    pub lookup: RecipientLookup,
    pub input: Input,
    pub state: ListState,
    items: Vec<ItemData>,
    filtered_index: Vec<usize /* index into items */>,
    filtered_input: Option<String>,
}

pub(crate) struct ItemData {
    channel_id: ChannelId,
    pub name: String,
    last_message_at: Option<u64>,
}

impl ItemData {
    pub fn is_unused_contact(&self) -> bool {
        matches!(self.channel_id, ChannelId::User(_)) && self.last_message_at.is_none()
    }
}

impl SelectChannel {
    pub fn is_phone_query(&self) -> bool {
        // Reserve even malformed phone queries so Enter cannot select a local chat.
        self.input.data.trim_start().starts_with('+')
    }

    pub fn is_lookup(&self) -> bool {
        self.input.data.starts_with('@') || self.is_phone_query()
    }

    pub fn close(&mut self) {
        self.is_shown = false;
        self.lookup = RecipientLookup::Idle;
        self.input.take();
        self.filtered_input = None;
    }

    pub fn reset(&mut self, storage: &dyn Storage) {
        self.lookup = RecipientLookup::Idle;
        self.input.take();
        self.items.clear();
        self.filtered_index.clear();
        self.state = ListState::default();
        self.reload(storage);
    }

    pub fn reload(&mut self, storage: &dyn Storage) {
        let selected = self.selected_channel_id().copied();
        let items = storage.channels().into_iter().map(|channel| ItemData {
            channel_id: channel.id,
            name: channel.name,
            last_message_at: storage
                .last_message(channel.id)
                .map(|message| message.arrived_at),
        });
        self.items.clear();
        self.items.extend(items);
        self.items.sort_by(|a, b| {
            b.last_message_at
                .cmp(&a.last_message_at)
                .then_with(|| a.name.cmp(&b.name))
        });

        self.filtered_input = None;
        self.filter_by_input();
        if let Some(id) = selected {
            let index = self
                .filtered_index
                .iter()
                .position(|&i| self.items[i].channel_id == id);
            self.state.select(index);
        }
    }

    pub fn prev(&mut self) {
        self.filter_by_input();
        if let Some(idx) = self.state.selected() {
            self.state.select(Some(idx.saturating_sub(1)));
        }
    }

    pub fn next(&mut self) {
        self.filter_by_input();
        let next = self.state.selected().map_or(0, |i| i + 1);
        if next < self.filtered_index.len() {
            self.state.select(Some(next));
        }
    }

    // Navigation and Enter can arrive before the next draw.
    fn filter_by_input(&mut self) {
        if self.is_lookup() {
            self.filtered_input = None;
            self.filtered_index.clear();
            self.state = ListState::default();
            return;
        }
        if self.filtered_input.as_ref() == Some(&self.input.data) {
            return;
        }
        let query = self.input.data.to_lowercase();
        let index = self.items.iter().enumerate().filter_map(|(idx, item)| {
            (query.is_empty() || item.name.to_lowercase().contains(&query)).then_some(idx)
        });
        self.filtered_index.clear();
        self.filtered_index.extend(index);
        self.filtered_input = Some(self.input.data.clone());
        self.state = ListState::default();
        if !self.filtered_index.is_empty() {
            self.state.select(Some(0));
        }
    }

    pub fn filtered_items(&mut self) -> impl Iterator<Item = &ItemData> {
        self.filter_by_input();
        self.filtered_index.iter().map(|&idx| &self.items[idx])
    }

    pub fn selected_channel_id(&mut self) -> Option<&ChannelId> {
        self.filter_by_input();
        let &idx = self.filtered_index.get(self.state.selected()?)?;
        Some(&self.items[idx].channel_id)
    }
}
