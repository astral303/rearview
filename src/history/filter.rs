//! Filters that hide sessions from the list, named for the user.

use super::Source;

/// The agent whose sessions a list or an agent command shows (`--agent`);
/// every agent's without one.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AgentFilter(Option<Source>);

impl AgentFilter {
    pub fn new(agent: Option<Source>) -> Self {
        Self(agent)
    }

    /// True when the filter shows `source`'s sessions.
    pub fn keeps(self, source: Source) -> bool {
        self.0.is_none_or(|agent| agent == source)
    }
}

impl HistoryFilter for AgentFilter {
    fn describe(&self) -> Vec<FilterTerm> {
        self.0
            .map(|agent| FilterTerm::new("agent", agent.label()))
            .into_iter()
            .collect()
    }
}

/// One term of a filter, as the list reports it: what was bounded, and what it
/// was bounded to.
///
/// Two parts rather than a sentence, so the list can set them out in columns
/// the way it sets out keys and their actions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FilterTerm {
    pub label: String,
    pub value: String,
}

impl FilterTerm {
    pub fn new(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
        }
    }
}

/// `label: value`, for output that has no columns.
impl std::fmt::Display for FilterTerm {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.label, self.value)
    }
}

/// A filter that hides sessions from the list, named for the user.
///
/// The TUI reports these when the list contains fewer sessions than the user
/// expects. Implement it for every filter that hides sessions from the list.
pub trait HistoryFilter {
    /// This filter's terms, or nothing when it constrains nothing.
    fn describe(&self) -> Vec<FilterTerm>;
}

/// Every term in force, named for the user.
pub fn active_filters(filters: &[&dyn HistoryFilter]) -> Vec<FilterTerm> {
    filters
        .iter()
        .flat_map(|filter| filter.describe())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed(Vec<FilterTerm>);

    impl HistoryFilter for Fixed {
        fn describe(&self) -> Vec<FilterTerm> {
            self.0.clone()
        }
    }

    #[test]
    fn only_filters_that_constrain_anything_contribute_terms() {
        let bounded = Fixed(vec![FilterTerm::new("since", "2026-08-17 13:45")]);
        let unbounded = Fixed(Vec::new());

        assert_eq!(
            active_filters(&[&bounded, &unbounded]),
            vec![FilterTerm::new("since", "2026-08-17 13:45")]
        );
        assert!(active_filters(&[&unbounded]).is_empty());
    }

    #[test]
    fn agent_filter_names_its_agent_as_agent_field_prints_it() {
        for provider in crate::history::provider::providers() {
            let source = provider.source();
            assert_eq!(
                AgentFilter::new(Some(source)).describe(),
                [FilterTerm::new("agent", source.label())]
            );
        }
        assert!(AgentFilter::default().describe().is_empty());
    }
}
