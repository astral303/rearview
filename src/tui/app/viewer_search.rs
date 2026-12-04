//! The viewer's search, on a thread of its own: building a large session's
//! search texts and matching them can take a noticeable time, and the
//! drawing thread keeps reading keys while it runs.

use super::latest_request::LatestRequestWorker;
use crate::search::SearchOrigin;
use crate::search::lexical::stops::{SessionStops, Stop, StopQuery};
use crate::tui::viewer::{ParsedConversation, StopTexts};
use std::sync::Arc;
use std::time::Duration;

/// A match of the texts for the query that ends with `None` once
/// `keep_going` returns false: [`find_stops`] outside tests.
pub(super) type SearchStops =
    Box<dyn Fn(&StopTexts, &str, &dyn Fn() -> bool) -> Option<SessionStops> + Send>;

/// The stops of `query` in `texts`; `None` once `keep_going` returns false.
pub(super) fn find_stops(
    texts: &StopTexts,
    query: &str,
    keep_going: &dyn Fn() -> bool,
) -> Option<SessionStops> {
    stops_in(texts.origins_and_texts(), query, keep_going)
}

/// The stops of `query` in the texts of `texts` that `is_searched` accepts,
/// given each text's index; each stop's text is numbered as in `texts`.
pub(super) fn find_stops_among(
    texts: &StopTexts,
    query: &str,
    is_searched: impl Fn(usize) -> bool,
) -> SessionStops {
    let texts = texts.texts();
    let searched = (0..texts.len())
        .filter(|&index| is_searched(index))
        .collect::<Vec<_>>();
    let found = stops_in(
        searched
            .iter()
            .map(|&index| (texts[index].origin, texts[index].text.as_str())),
        query,
        &|| true,
    )
    .expect("a search that keeps going ends");
    SessionStops {
        rule: found.rule,
        stops: found
            .stops
            .into_iter()
            .map(|stop| Stop {
                text: searched[stop.text],
                ..stop
            })
            .collect(),
    }
}

fn stops_in<'t>(
    origins_and_texts: impl Iterator<Item = (SearchOrigin, &'t str)>,
    query: &str,
    keep_going: &dyn Fn() -> bool,
) -> Option<SessionStops> {
    StopQuery::parse(query)
        .finder()
        .session_stops(origins_and_texts, keep_going)
}

/// The list's query an open carries into the viewer, with the texts of the
/// opened conversation and their stops.
pub(super) struct CarriedSearch {
    pub(super) query: String,
    pub(super) texts: Arc<StopTexts>,
    pub(super) stops: SessionStops,
}

impl CarriedSearch {
    /// The stops of `query` in `conversation`, found on the thread that read
    /// it, before its first render.
    pub(super) fn find(conversation: &ParsedConversation, query: String) -> Self {
        let texts = Arc::new(StopTexts::of(conversation));
        let stops = find_stops(&texts, &query, &|| true).expect("a search that keeps going ends");
        Self {
            query,
            texts,
            stops,
        }
    }
}

/// The texts a search reads: built, or to build from a conversation.
pub(super) enum SearchedTexts {
    Built(Arc<StopTexts>),
    /// `texts`, when there are any, with the entries from `first_changed`
    /// on built again from `conversation`: in place, when the search has the
    /// only share of `texts`.
    ToBuild {
        conversation: Arc<ParsedConversation>,
        texts: Option<Arc<StopTexts>>,
        first_changed: usize,
    },
}

impl SearchedTexts {
    fn built(self) -> Arc<StopTexts> {
        match self {
            Self::Built(texts) => texts,
            Self::ToBuild {
                conversation,
                texts,
                first_changed,
            } => Arc::new(match texts {
                Some(texts) => {
                    let mut texts = Arc::unwrap_or_clone(texts);
                    texts.rebuild_from(&conversation, first_changed);
                    texts
                }
                None => StopTexts::of(&conversation),
            }),
        }
    }
}

struct Request {
    texts: SearchedTexts,
    query: String,
}

/// The stops a search found in `texts`.
pub(super) struct Found {
    pub(super) texts: Arc<StopTexts>,
    pub(super) stops: SessionStops,
}

/// The app's end of the `viewer-search` thread.
pub(super) struct ViewerSearchWorker(LatestRequestWorker<Request, Found>);

impl ViewerSearchWorker {
    pub(super) fn spawn() -> Self {
        Self::spawn_with(Box::new(find_stops))
    }

    /// The worker, searching with `search`. A search superseded while it
    /// runs stops at its next check of `keep_going`.
    pub(super) fn spawn_with(search: SearchStops) -> Self {
        Self(LatestRequestWorker::spawn(
            "viewer-search",
            move |request: Request, keep_going| {
                let texts = request.texts.built();
                let stops = search(&texts, &request.query, keep_going)?;
                Some(Found { texts, stops })
            },
        ))
    }

    /// Search `texts` for `query`, superseding the running search.
    pub(super) fn search(&mut self, texts: SearchedTexts, query: String) {
        self.0.request(Request { texts, query });
    }

    /// Stop the running search at its next check; its stops aren't received.
    pub(super) fn stop(&self) {
        self.0.stop();
    }

    /// The stops of the newest search, waiting up to `wait` for them; `None`
    /// when the stops that arrived are of an earlier or a stopped search. A
    /// panic on the search's thread resumes here.
    pub(super) fn newest_found(&mut self, wait: Duration) -> Option<Found> {
        self.0.newest_response(wait)
    }
}
