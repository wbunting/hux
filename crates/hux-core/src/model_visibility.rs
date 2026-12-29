//! Picker preferences, not an authorization policy. Match exact IDs, never substrings.
pub fn hidden(rules: &[String], provider: &str, id: &str) -> bool {
    !id.is_empty() && rules.iter().any(|rule| {
        rule == id || rule.strip_prefix(provider).and_then(|r| r.strip_prefix(':')) == Some(id)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_and_global_ids_are_exact() {
        let rules = ["pi:router/a".into(), "b".into()];
        assert!(hidden(&rules, "pi", "router/a"));
        assert!(!hidden(&rules, "other", "router/a"));
        assert!(!hidden(&rules, "pi", "router/ab"));
        assert!(hidden(&rules, "other", "b"));
    }
}
