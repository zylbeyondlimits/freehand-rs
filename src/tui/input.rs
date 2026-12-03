#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    Emacs,
    ViInsert,
    ViNormal,
    ViVisualBlock,
}

#[derive(Debug)]
pub struct Input {
    pub text: String,
    pub cursor: usize,
    pub mode: InputMode,
    pub history: Vec<String>,
    pub history_pos: Option<usize>,
}

impl Default for Input {
    fn default() -> Self {
        Self {
            text: String::new(),
            cursor: 0,
            mode: InputMode::Emacs,
            history: Vec::new(),
            history_pos: None,
        }
    }
}
impl Input {
    pub fn insert(&mut self, c: char) {
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8()
    }
    pub fn insert_str(&mut self, text: &str) {
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len()
    }
    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            let prev = self.text[..self.cursor]
                .char_indices()
                .next_back()
                .map(|(i, _)| i)
                .unwrap_or(0);
            self.text.replace_range(prev..self.cursor, "");
            self.cursor = prev
        }
    }
    pub fn paste_token_expand(&mut self, token: &str, path: &str) {
        self.text = self.text.replacen(token, path, 1)
    }
    pub fn submit(&mut self) -> Option<String> {
        let s = self.text.trim().to_string();
        if s.is_empty() {
            return None;
        }
        self.history.push(s.clone());
        self.history_pos = None;
        self.text.clear();
        self.cursor = 0;
        Some(s)
    }
}
