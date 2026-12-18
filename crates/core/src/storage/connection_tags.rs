/// Parse comma- or whitespace-separated connection tags, including full-width commas.
pub fn parse_connection_tags(input: &str) -> Option<Vec<String>> {
    let mut tags: Vec<String> = Vec::new();
    for part in input.split(|c: char| c == ',' || c == '，' || c.is_whitespace()) {
        let tag = part.trim_matches('#');
        if !tag.is_empty() && !tags.iter().any(|item| item.eq_ignore_ascii_case(tag)) {
            tags.push(tag.to_owned());
        }
    }
    (!tags.is_empty()).then_some(tags)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ssh_jms_and_forwarding_tag_input_identically() {
        assert_eq!(
            Some(vec!["prod".into(), "nginx".into(), "数据库".into()]),
            parse_connection_tags(" #prod nginx，PROD,数据库 nginx ")
        );
        assert_eq!(None, parse_connection_tags(" # ,， "));
    }
}
