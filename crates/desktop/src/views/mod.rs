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

pub(crate) fn disambiguated_display_names<'a>(
    entries: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> BTreeMap<String, String> {
    let entries: Vec<(&str, &str)> = entries.into_iter().collect();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for (_, display) in &entries {
        *counts.entry((*display).to_owned()).or_default() += 1;
    }
    entries
        .into_iter()
        .map(|(name, display)| {
            let mut text = display.to_string();
            if counts[display] > 1 && display != name {
                text = format!("{display} ({name})");
                let mut suffix = 2;
                while counts.contains_key(&text) {
                    text = format!("{display} ({name}) {suffix}");
                    suffix += 1;
                }
                counts.insert(text.clone(), 1);
            }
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
    fn generated_labels_leave_existing_display_names_available() {
        let qualified = disambiguated_display_names([
            ("risk_high", "Risk"),
            ("risk_low", "Risk"),
            ("summary", "Risk (risk_high)"),
            ("extra", "Risk (risk_high) 2"),
        ]);
        assert_eq!(qualified["risk_high"], "Risk (risk_high) 3");
        assert_eq!(qualified["risk_low"], "Risk (risk_low)");
        assert_eq!(qualified["summary"], "Risk (risk_high)");
        assert_eq!(qualified["extra"], "Risk (risk_high) 2");
    }

    #[test]
    fn a_unique_display_name_passes_through() {
        let qualified = disambiguated_display_names([("a", "Alpha"), ("b", "Beta")]);
        assert_eq!(qualified["a"], "Alpha");
        assert_eq!(qualified["b"], "Beta");
    }
}
