use gpui::{Hsla, hsla};

#[derive(Clone, Debug, PartialEq)]
pub struct TagAssignment {
    pub name: String,
    pub color: Hsla,
}

#[derive(Clone, Debug, Default)]
pub struct TagPalette {
    colors: std::sync::Arc<Vec<TagAssignment>>,
}

impl TagPalette {
    pub fn new(tags: impl IntoIterator<Item = String>) -> Self {
        let mut tags: Vec<String> = tags.into_iter().collect();
        tags.sort_by_key(|tag| tag.to_lowercase());
        tags.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        let total = tags.len().max(1) as f32;
        let colors = tags
            .into_iter()
            .enumerate()
            .map(|(index, name)| TagAssignment {
                name,
                color: hsla(index as f32 / total, 0.62, 0.64, 1.0),
            })
            .collect();
        Self {
            colors: std::sync::Arc::new(colors),
        }
    }

    pub fn color(&self, tag: &str) -> Hsla {
        self.colors
            .iter()
            .find(|item| item.name.eq_ignore_ascii_case(tag))
            .map(|item| item.color)
            .unwrap_or_else(|| hsla(0.6, 0.60, 0.64, 1.0))
    }
}

pub fn tag_assignments(names: &[impl AsRef<str>]) -> Vec<TagAssignment> {
    TagPalette::new(names.iter().map(|name| name.as_ref().to_owned()))
        .colors
        .as_ref()
        .clone()
}
