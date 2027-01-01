pub mod a11y;
pub(crate) mod conflict;
pub mod create;
pub mod detail;
pub mod glyphs;
pub mod leave;
pub mod list;
pub mod list_settings;
pub mod sidebar;
pub mod sources;
pub mod subtasks;
pub(crate) mod sync;
pub mod triage;
pub mod undo;

use std::collections::BTreeMap;

use cadet_core::ProjectConfig;

pub(crate) fn field_display_name<'a>(config: Option<&'a ProjectConfig>, name: &'a str) -> &'a str {
    config
        .and_then(|cfg| cfg.fields.iter().find(|def| def.name == name))
        .map_or(name, cadet_core::FieldDef::display_name)
}

// A display name several fields share gains its key in parentheses; one equal to its own key stays.
pub(crate) fn disambiguated_display_names<'a>(
    entries: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> BTreeMap<String, String> {
    let entries: Vec<(&str, &str)> = entries.into_iter().collect();
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for (_, display) in &entries {
        *counts.entry(display).or_default() += 1;
    }
    entries
        .into_iter()
        .map(|(name, display)| {
            let text = if counts[display] > 1 && display != name {
                format!("{display} ({name})")
            } else {
                display.to_string()
            };
            (name.to_string(), text)
        })
        .collect()
}

pub(crate) fn config_display_names(cfg: &ProjectConfig) -> impl IntoIterator<Item = (&str, &str)> {
    cfg.fields
        .iter()
        .map(|def| (def.name.as_str(), def.display_name()))
}

pub(crate) fn qualified_display_name_map(cfg: &ProjectConfig) -> BTreeMap<String, String> {
    disambiguated_display_names(config_display_names(cfg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_display_names_gain_their_key_and_bare_keys_stay() {
        let qualified = disambiguated_display_names([
            ("risk_high", "Risk"),
            ("risk_low", "Risk"),
            ("risk", "risk"),
            ("hazard", "risk"),
        ]);
        assert_eq!(qualified["risk_high"], "Risk (risk_high)");
        assert_eq!(qualified["risk_low"], "Risk (risk_low)");
        assert_eq!(qualified["risk"], "risk");
        assert_eq!(qualified["hazard"], "risk (hazard)");
    }

    #[test]
    fn a_unique_display_name_passes_through() {
        let qualified = disambiguated_display_names([("a", "Alpha"), ("b", "Beta")]);
        assert_eq!(qualified["a"], "Alpha");
        assert_eq!(qualified["b"], "Beta");
    }
}
