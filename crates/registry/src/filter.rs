use toml_edit::Item;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectPattern(String);

impl ProjectPattern {
    pub fn parse(raw: &str) -> Result<Self, String> {
        validate_project_pattern(raw)?;
        Ok(Self(raw.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_wildcard(&self) -> bool {
        self.0.contains('*')
    }

    pub fn matches(&self, project_id: &str) -> bool {
        if self.is_wildcard() {
            wildcard_matches(&self.0, project_id)
        } else {
            self.0 == project_id
        }
    }
}

fn validate_project_pattern(pattern: &str) -> Result<(), String> {
    if pattern.is_empty() {
        return Err("invalid project pattern ``: must not be empty".into());
    }
    if pattern.len() > 64 {
        return Err(format!(
            "invalid project pattern `{pattern}`: must be at most 64 characters"
        ));
    }
    if pattern == "." || pattern == ".." {
        return Err(format!("invalid project pattern `{pattern}`"));
    }
    if !pattern
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'*'))
    {
        return Err(format!(
            "invalid project pattern `{pattern}`: use only ASCII letters, digits, `-`, `_`, `.`, or `*`"
        ));
    }
    Ok(())
}

fn wildcard_matches(pattern: &str, value: &str) -> bool {
    let (p, v) = (pattern.as_bytes(), value.as_bytes());
    let (mut pi, mut vi) = (0, 0);
    let (mut star_pi, mut star_vi) = (None, 0);
    while vi < v.len() {
        if pi < p.len() && p[pi] == b'*' {
            star_pi = Some(pi);
            star_vi = vi;
            pi += 1;
        } else if pi < p.len() && p[pi] == v[vi] {
            pi += 1;
            vi += 1;
        } else if let Some(sp) = star_pi {
            star_vi += 1;
            vi = star_vi;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterDecision<'a> {
    Included,
    Excluded { pattern: &'a str },
    NotIncluded,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectFilter {
    pub projects: Option<Vec<ProjectPattern>>,
    pub exclude: Vec<ProjectPattern>,
}

impl ProjectFilter {
    pub fn parse(projects: Option<&[String]>, exclude: Option<&[String]>) -> Result<Self, String> {
        let projects = projects
            .map(|list| {
                if list.is_empty() {
                    return Err(
                        "`projects` must be a non-empty list of project ids or patterns".into(),
                    );
                }
                list.iter()
                    .map(|entry| {
                        ProjectPattern::parse(entry).map_err(|err| format!("in `projects`: {err}"))
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?;
        let exclude = match exclude {
            Some(list) => list
                .iter()
                .map(|entry| {
                    ProjectPattern::parse(entry).map_err(|err| format!("in `exclude`: {err}"))
                })
                .collect::<Result<Vec<_>, _>>()?,
            None => Vec::new(),
        };
        Ok(Self { projects, exclude })
    }

    pub fn parse_toml(
        projects_item: Option<&Item>,
        exclude_item: Option<&Item>,
    ) -> Result<Self, String> {
        let projects = projects_item
            .map(|item| {
                parse_string_list(item)
                    .filter(|ids| !ids.is_empty())
                    .ok_or("`projects` must be a non-empty list of project ids or patterns")
            })
            .transpose()?;
        let exclude = exclude_item
            .map(|item| {
                parse_string_list(item).ok_or("`exclude` must be a list of project ids or patterns")
            })
            .transpose()?;
        Self::parse(projects.as_deref(), exclude.as_deref())
    }

    pub fn decision(&self, project_id: &str) -> FilterDecision<'_> {
        if let Some(pat) = self.exclude.iter().find(|pat| pat.matches(project_id)) {
            return FilterDecision::Excluded {
                pattern: pat.as_str(),
            };
        }
        match &self.projects {
            None => FilterDecision::Included,
            Some(list) if list.iter().any(|pat| pat.matches(project_id)) => {
                FilterDecision::Included
            }
            Some(_) => FilterDecision::NotIncluded,
        }
    }

    pub fn matches(&self, project_id: &str) -> bool {
        matches!(self.decision(project_id), FilterDecision::Included)
    }

    pub fn project_patterns(&self) -> Option<Vec<String>> {
        self.projects
            .as_ref()
            .map(|list| list.iter().map(|p| p.as_str().to_string()).collect())
    }

    pub fn exclude_patterns(&self) -> Vec<String> {
        self.exclude
            .iter()
            .map(|p| p.as_str().to_string())
            .collect()
    }
}

fn parse_string_list(item: &Item) -> Option<Vec<String>> {
    item.as_array()?
        .iter()
        .map(|entry| entry.as_str().map(str::to_string))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_matching_covers_stars_literals_and_case() {
        assert!(wildcard_matches("*", ""));
        assert!(wildcard_matches("*", "anything"));
        assert!(wildcard_matches("private-*", "private-"));
        assert!(wildcard_matches("private-*", "private-notes"));
        assert!(!wildcard_matches("private-*", "Private-notes"));
        assert!(!wildcard_matches("private-*", "my-private-notes"));
        assert!(wildcard_matches("*-prod", "app-prod"));
        assert!(!wildcard_matches("*-prod", "app-prod-2"));
        assert!(wildcard_matches("a*b*c", "abc"));
        assert!(wildcard_matches("a*b*c", "axxxbyyybzzzc"));
        assert!(!wildcard_matches("a*b*c", "axxxbyyy"));
        assert!(wildcard_matches("**", "abc"));
        assert!(wildcard_matches("exact", "exact"));
        assert!(!wildcard_matches("exact", "exact2"));
        assert!(!wildcard_matches("exact", "Exact"));
    }

    #[test]
    fn filter_applies_projects_and_exclude_with_exclusion_winning() {
        let all = ProjectFilter::default();
        assert_eq!(all.decision("anything"), FilterDecision::Included);

        let f = ProjectFilter::parse(
            Some(&["*".into()]),
            Some(&["private-*".into(), "secret".into()]),
        )
        .unwrap();
        assert_eq!(f.decision("work"), FilterDecision::Included);
        assert_eq!(
            f.decision("private-notes"),
            FilterDecision::Excluded {
                pattern: "private-*"
            }
        );
        assert_eq!(
            f.decision("secret"),
            FilterDecision::Excluded { pattern: "secret" }
        );
        assert_eq!(f.decision("Private-notes"), FilterDecision::Included);

        let exact_clash = ProjectFilter::parse(
            Some(&["work".into(), "team-*".into()]),
            Some(&["work".into(), "team-secret".into()]),
        )
        .unwrap();
        assert_eq!(
            exact_clash.decision("work"),
            FilterDecision::Excluded { pattern: "work" }
        );
        assert_eq!(
            exact_clash.decision("team-secret"),
            FilterDecision::Excluded {
                pattern: "team-secret"
            }
        );
        assert_eq!(exact_clash.decision("team-open"), FilterDecision::Included);
        assert_eq!(exact_clash.decision("other"), FilterDecision::NotIncluded);
    }

    #[test]
    fn pattern_validation_rejects_bad_entries_and_names_them() {
        for bad in ["", ".", "..", "a/b", "a b", "a?b", "a[0]", "café"] {
            let err = ProjectPattern::parse(bad).unwrap_err();
            assert!(err.contains(bad), "{bad}: {err}");
        }
        let long = "a".repeat(65);
        let err = ProjectPattern::parse(&long).unwrap_err();
        assert!(err.contains(&long), "{err}");

        assert!(ProjectPattern::parse("*").is_ok());
        assert!(ProjectPattern::parse("team-*_1.2").is_ok());
    }

    #[test]
    fn parse_toml_validates_array_shapes_and_empty_lists() {
        let doc = |src: &str| src.parse::<toml_edit::DocumentMut>().unwrap();

        let empty_excl = doc("exclude = []\n");
        let parsed =
            ProjectFilter::parse_toml(empty_excl.get("projects"), empty_excl.get("exclude"))
                .unwrap();
        assert_eq!(parsed.projects, None);
        assert!(parsed.exclude.is_empty());

        let empty_proj = doc("projects = []\n");
        assert!(
            ProjectFilter::parse_toml(empty_proj.get("projects"), empty_proj.get("exclude"))
                .unwrap_err()
                .contains("non-empty list")
        );

        let bad_proj = doc("projects = [\"ok\", 1]\n");
        assert!(
            ProjectFilter::parse_toml(bad_proj.get("projects"), bad_proj.get("exclude"))
                .unwrap_err()
                .contains("non-empty list")
        );

        let bad_excl = doc("exclude = [1]\n");
        assert!(
            ProjectFilter::parse_toml(bad_excl.get("projects"), bad_excl.get("exclude"))
                .unwrap_err()
                .contains("`exclude` must be a list")
        );
    }
}
