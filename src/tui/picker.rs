use serde_json::Value;

#[derive(Debug, Clone)]
pub struct Picker {
    pub title: String,
    pub items: Vec<(String, String)>,
    pub selected: usize,
    pub query: String,
}

impl Picker {
    pub fn new(title: impl Into<String>, items: Vec<(String, String)>) -> Self {
        Self {
            title: title.into(),
            items,
            selected: 0,
            query: String::new(),
        }
    }

    pub fn commands() -> Self {
        Self::new(
            "Commands",
            crate::commands::MENU
                .iter()
                .map(|(n, d)| (n.to_string(), d.to_string()))
                .collect(),
        )
    }

    pub fn filtered(&self) -> Vec<&(String, String)> {
        let q = self.query.to_ascii_lowercase();
        self.items
            .iter()
            .filter(|(n, d)| {
                q.is_empty()
                    || n.to_ascii_lowercase().contains(&q)
                    || d.to_ascii_lowercase().contains(&q)
            })
            .collect()
    }

    pub fn clamp_selection(&mut self) {
        let len = self.filtered().len();
        if len == 0 {
            self.selected = 0;
        } else {
            self.selected = self.selected.min(len - 1);
        }
    }

    pub fn move_up(&mut self) {
        self.clamp_selection();
        self.selected = self.selected.saturating_sub(1);
    }

    pub fn move_down(&mut self) {
        self.clamp_selection();
        let len = self.filtered().len();
        if len > 0 {
            self.selected = (self.selected + 1).min(len - 1);
        }
    }

    pub fn insert_query(&mut self, text: &str) {
        self.query.push_str(text);
        self.selected = 0;
        self.clamp_selection();
    }

    pub fn backspace(&mut self) {
        self.query.pop();
        self.selected = 0;
        self.clamp_selection();
    }

    pub fn choose(&self) -> Option<String> {
        self.filtered().get(self.selected).map(|x| x.0.clone())
    }

    pub fn choose_row(&self) -> Option<(String, String)> {
        self.filtered()
            .get(self.selected)
            .map(|x| (x.0.clone(), x.1.clone()))
    }

    pub fn from_json(v: &Value) -> Self {
        let items = v
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| {
                        Some((
                            x.get("name")?.as_str()?.to_string(),
                            x.get("description")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self::new("Choose", items)
    }
}
