use crate::chat::ChatLog;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub query: usize,
    pub row: usize,
    pub text: String,
}

pub fn entries(chat: &ChatLog, prompt_rows: &[usize]) -> Vec<TreeEntry> {
    let mut query = 0;
    let mut entries = Vec::new();
    for item in chat.iter() {
        if let crate::chat::ChatItem::User(text) = item {
            entries.push(TreeEntry {
                query: query + 1,
                row: prompt_rows.get(query).copied().unwrap_or(0),
                text: text.split('\n').next().unwrap_or_default().to_owned(),
            });
            query += 1;
        }
    }
    entries
}
