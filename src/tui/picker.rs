use serde_json::Value;

#[derive(Debug, Clone)]
pub struct Picker {
    pub title: String,
    pub items: Vec<(String, String)>,
    pub selected: usize,
    pub query: String,
}

impl Picker {
    pub fn commands() -> Self {
        Self {
            title: "Commands".into(),
            items: crate::commands::MENU
                .iter()
                .map(|(n, d)| (n.to_string(), d.to_string()))
                .collect(),
            selected: 0,
            query: String::new(),
        }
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
    pub fn choose(&self) -> Option<String> {
        self.filtered().get(self.selected).map(|x| x.0.clone())
    }
    pub fn from_json(v: &Value) -> Self {
        let items = v
            .as_array()
            .unwrap_or(&vec![])
            .iter()
            .filter_map(|x| {
                Some((
                    x.get("name")?.as_str()?.to_string(),
                    x.get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                ))
            })
            .collect();
        Self {
            title: "Choose".into(),
            items,
            selected: 0,
            query: String::new(),
        }
    }
}
