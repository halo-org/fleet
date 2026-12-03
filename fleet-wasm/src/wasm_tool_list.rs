use crate::WasmError;
use core::time::Duration;
use fleet_core::{Tool, ToolAlias};
use futures_util::{
    FutureExt as _,
    future::{BoxFuture, WeakShared},
};
use std::{
    collections::{BTreeMap, btree_map::Entry},
    sync::{Arc, Mutex, Weak},
};
use tokio::time::Instant;

/// How long a list is used without listing again after a failed refresh, and how long a list
/// is kept before a missing tool or toolkit is looked for again.
const REFRESH_INTERVAL: Duration = Duration::from_secs(10);

type Listing = BoxFuture<'static, Result<Arc<ToolList>, Arc<WasmError>>>;

/// A provider's tools and toolkits as it last listed them.
///
/// Clones share the list. Concurrent needs share one call to list the tools, which is cancelled
/// when no need waits for it. After a failed call, an earlier list is used and the tools are not
/// listed again within [`REFRESH_INTERVAL`].
#[derive(Clone, Default)]
pub struct WasmToolList(Arc<Mutex<State>>);

/// A provider's tools and toolkits, named relative to the provider.
///
/// Toolkits share the definitions of their tools with the list.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ToolList {
    tools: BTreeMap<String, Arc<Tool>>,
    toolkits: BTreeMap<String, BTreeMap<ToolAlias, Arc<Tool>>>,
}

/// The lists a need may use without listing again.
#[derive(Clone, Copy, Debug)]
pub enum Reuse {
    /// A list that has not expired, or that failed to refresh within the refresh interval.
    Fresh,
    /// A list whose last refresh ended within the refresh interval.
    Recent,
    /// Any list.
    Any,
}

#[derive(Default)]
struct State {
    list: Option<Listed>,
    /// When the last call ended.
    checked: Option<Instant>,
    /// Whether the last call failed.
    failed: bool,
    listing: Option<WeakShared<Listing>>,
    generation: u64,
}

struct Listed {
    list: Arc<ToolList>,
    received: Instant,
    /// How long the list may be reused, or `None` until it is forgotten.
    max_age: Option<Duration>,
}

impl WasmToolList {
    /// Returns the list, listing the tools unless a list may be reused.
    pub(crate) async fn get<F>(
        &self,
        reuse: Reuse,
        list: impl FnOnce() -> F,
    ) -> Result<Arc<ToolList>, Arc<WasmError>>
    where
        F: Future<Output = Result<(ToolList, Option<Duration>), WasmError>> + Send + 'static,
    {
        let listing = {
            let mut state = self.0.lock().expect("tool list lock is not poisoned");
            if let Some(list) = state.reusable(reuse, Instant::now()) {
                return Ok(list);
            }
            let generation = state.generation;
            let listing = state.listing.as_ref().and_then(WeakShared::upgrade);
            listing.unwrap_or_else(|| {
                let weak = Arc::downgrade(&self.0);
                let list = list();
                let listing = async move { finish(&weak, generation, list.await) }
                    .boxed()
                    .shared();
                state.listing = listing.downgrade();
                listing
            })
        };
        listing.await
    }

    /// Drops the list and any call in progress to replace it.
    pub(crate) fn forget(&self) {
        let mut state = self.0.lock().expect("tool list lock is not poisoned");
        *state = State {
            generation: state.generation.wrapping_add(1),
            ..State::default()
        };
    }
}

impl ToolList {
    /// Returns a list of tools and toolkits, whose tools are given as aliases and tool names.
    ///
    /// # Errors
    ///
    /// Returns an error if a tool or toolkit name is repeated, or a toolkit repeats an alias or
    /// names a tool that is not listed.
    pub(crate) fn new(
        tools: Vec<Tool>,
        toolkits: Vec<(String, Vec<(String, String)>)>,
    ) -> Result<Self, WasmError> {
        let mut list = Self::default();
        for tool in tools {
            match list.tools.entry(tool.name.to_string()) {
                Entry::Vacant(entry) => entry.insert(Arc::new(tool)),
                Entry::Occupied(entry) => {
                    return Err(WasmError::invalid_tool_list(format!(
                        "tool {} is listed more than once",
                        entry.key(),
                    )));
                }
            };
        }
        for (name, aliases) in toolkits {
            let mut toolkit = BTreeMap::new();
            for (alias, tool) in aliases {
                let Some(tool) = list.tools.get(&tool) else {
                    return Err(WasmError::invalid_tool_list(format!(
                        "toolkit {name} names unlisted tool {tool}",
                    )));
                };
                match toolkit.entry(ToolAlias::from(alias)) {
                    Entry::Vacant(entry) => entry.insert(tool.clone()),
                    Entry::Occupied(entry) => {
                        return Err(WasmError::invalid_tool_list(format!(
                            "toolkit {name} repeats alias {}",
                            entry.key(),
                        )));
                    }
                };
            }
            match list.toolkits.entry(name) {
                Entry::Vacant(entry) => entry.insert(toolkit),
                Entry::Occupied(entry) => {
                    return Err(WasmError::invalid_tool_list(format!(
                        "toolkit {} is listed more than once",
                        entry.key(),
                    )));
                }
            };
        }
        Ok(list)
    }

    /// Returns the listed tools in order of their names.
    pub fn tools(&self) -> impl Iterator<Item = &Tool> {
        self.tools.values().map(AsRef::as_ref)
    }

    /// Returns the listed toolkits in order of their names, each with its tools by their aliases.
    pub fn toolkits(&self) -> impl Iterator<Item = (&str, &BTreeMap<ToolAlias, Arc<Tool>>)> {
        self.toolkits
            .iter()
            .map(|(name, toolkit)| (name.as_str(), toolkit))
    }

    /// Returns a listed tool.
    pub(crate) fn tool(&self, name: &str) -> Option<&Tool> {
        self.tools.get(name).map(AsRef::as_ref)
    }

    /// Returns the tools of a listed toolkit by their aliases.
    pub(crate) fn toolkit(&self, name: &str) -> Option<&BTreeMap<ToolAlias, Arc<Tool>>> {
        self.toolkits.get(name)
    }
}

impl State {
    fn reusable(&self, reuse: Reuse, now: Instant) -> Option<Arc<ToolList>> {
        let listed = self.list.as_ref()?;
        let recent = self
            .checked
            .is_some_and(|checked| now.saturating_duration_since(checked) < REFRESH_INTERVAL);
        let reusable = match reuse {
            Reuse::Fresh => {
                listed
                    .max_age
                    .is_none_or(|max_age| now.saturating_duration_since(listed.received) < max_age)
                    || (self.failed && recent)
            }
            Reuse::Recent => recent,
            Reuse::Any => true,
        };
        reusable.then(|| listed.list.clone())
    }
}

fn finish(
    state: &Weak<Mutex<State>>,
    generation: u64,
    result: Result<(ToolList, Option<Duration>), WasmError>,
) -> Result<Arc<ToolList>, Arc<WasmError>> {
    let result = result.map(|(list, max_age)| (Arc::new(list), max_age));
    let Some(state) = state.upgrade() else {
        return result.map(|(list, _)| list).map_err(Arc::new);
    };
    let mut state = state.lock().expect("tool list lock is not poisoned");
    if state.generation != generation {
        return result.map(|(list, _)| list).map_err(Arc::new);
    }
    let now = Instant::now();
    state.listing = None;
    state.checked = Some(now);
    state.failed = result.is_err();
    match result {
        Ok((list, max_age)) => {
            state.list = Some(Listed {
                list: list.clone(),
                received: now,
                max_age,
            });
            Ok(list)
        }
        Err(error) => state
            .list
            .as_ref()
            .map(|listed| listed.list.clone())
            .ok_or_else(|| Arc::new(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use fleet_core::JsonObject;
    use futures_util::future;

    fn tool(name: &str) -> Tool {
        Tool {
            name: name.into(),
            description: None,
            is_async: false,
            input_schema: JsonObject::new(),
            output_schema: None,
            extensions: JsonObject::new(),
        }
    }

    /// Lists `second` and `first`, counting calls and failing when `fail` is set.
    #[derive(Default)]
    struct Tools {
        calls: AtomicUsize,
        fail: AtomicBool,
    }

    impl Tools {
        fn list(
            &self,
            max_age: Option<Duration>,
        ) -> impl Future<Output = Result<(ToolList, Option<Duration>), WasmError>> + use<> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let result = if self.fail.load(Ordering::Relaxed) {
                Err(WasmError::provider("unavailable".into()))
            } else {
                ToolList::new(vec![tool("second"), tool("first")], vec![])
                    .map(|list| (list, max_age))
            };
            async move {
                tokio::time::sleep(Duration::from_secs(1)).await;
                result
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::Relaxed)
        }
    }

    async fn names(
        list: &WasmToolList,
        tools: &Tools,
        reuse: Reuse,
        max_age: Option<Duration>,
    ) -> Vec<String> {
        list.get(reuse, || tools.list(max_age))
            .await
            .unwrap()
            .tools
            .keys()
            .cloned()
            .collect()
    }

    fn run(test: impl Future<Output = ()>) {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(test);
    }

    fn toolkit(name: &str, tools: &[(&str, &str)]) -> (String, Vec<(String, String)>) {
        (
            name.into(),
            tools
                .iter()
                .map(|&(alias, tool)| (alias.into(), tool.into()))
                .collect(),
        )
    }

    #[test]
    fn toolkits_alias_listed_tools() {
        let list = ToolList::new(
            vec![tool("read"), tool("write")],
            vec![
                toolkit("default", &[("read", "read"), ("write", "write")]),
                toolkit("files", &[("load", "read"), ("read", "read")]),
                toolkit("empty", &[]),
            ],
        )
        .unwrap();

        let aliases = |name| {
            list.toolkit(name)
                .unwrap()
                .iter()
                .map(|(alias, tool)| (alias.to_string(), tool.name.to_string()))
                .collect::<Vec<_>>()
        };
        assert_eq!(list.tool("read"), Some(&tool("read")));
        assert_eq!(list.tool("files"), None);
        assert_eq!(
            aliases("default"),
            [
                ("read".into(), "read".into()),
                ("write".into(), "write".into())
            ],
        );
        assert_eq!(
            aliases("files"),
            [
                ("load".into(), "read".into()),
                ("read".into(), "read".into())
            ],
        );
        assert_eq!(aliases("empty"), []);
        assert_eq!(list.toolkit("read"), None);
    }

    #[test]
    fn invalid_lists_are_rejected() {
        let cases = [
            (
                vec![tool("read")],
                vec![toolkit("files", &[("write", "write")])],
                "toolkit files names unlisted tool write",
            ),
            (
                vec![tool("read"), tool("write")],
                vec![toolkit("files", &[("file", "read"), ("file", "write")])],
                "toolkit files repeats alias file",
            ),
            (
                vec![tool("read")],
                vec![toolkit("files", &[]), toolkit("files", &[])],
                "toolkit files is listed more than once",
            ),
            (
                vec![tool("read"), tool("read")],
                vec![],
                "tool read is listed more than once",
            ),
        ];

        for (tools, toolkits, message) in cases {
            let error = ToolList::new(tools, toolkits).unwrap_err();
            assert_eq!(error.to_string(), format!("invalid tool list: {message}"));
        }
    }

    #[test]
    fn lists_are_reused_until_they_expire() {
        let list = WasmToolList::default();
        let tools = Tools::default();
        let max_age = Some(Duration::from_secs(60));

        run(async {
            let listed = names(&list, &tools, Reuse::Fresh, max_age).await;
            assert_eq!(listed, ["first", "second"]);
            tokio::time::advance(Duration::from_secs(59)).await;
            names(&list, &tools, Reuse::Fresh, max_age).await;
            assert_eq!(tools.calls(), 1);
            tokio::time::advance(Duration::from_secs(1)).await;
            names(&list, &tools, Reuse::Fresh, max_age).await;
            assert_eq!(tools.calls(), 2);
        });
    }

    #[test]
    fn lists_without_a_max_age_are_reused_until_forgotten() {
        let list = WasmToolList::default();
        let tools = Tools::default();

        run(async {
            names(&list, &tools, Reuse::Fresh, None).await;
            tokio::time::advance(Duration::from_hours(24)).await;
            names(&list, &tools, Reuse::Fresh, None).await;
            assert_eq!(tools.calls(), 1);
            list.forget();
            names(&list, &tools, Reuse::Fresh, None).await;
            assert_eq!(tools.calls(), 2);
        });
    }

    #[test]
    fn lists_with_a_zero_max_age_are_not_reused() {
        let list = WasmToolList::default();
        let tools = Tools::default();
        let max_age = Some(Duration::ZERO);

        run(async {
            names(&list, &tools, Reuse::Fresh, max_age).await;
            names(&list, &tools, Reuse::Fresh, max_age).await;
            assert_eq!(tools.calls(), 2);
            names(&list, &tools, Reuse::Any, max_age).await;
            assert_eq!(tools.calls(), 2);
        });
    }

    #[test]
    fn concurrent_needs_share_one_call() {
        let list = WasmToolList::default();
        let tools = Tools::default();
        let max_age = Some(Duration::ZERO);

        run(async {
            let [first, second, third] = future::join_all([
                names(&list, &tools, Reuse::Fresh, max_age),
                names(&list, &tools, Reuse::Recent, max_age),
                names(&list, &tools, Reuse::Any, max_age),
            ])
            .await
            .try_into()
            .unwrap();
            assert_eq!(tools.calls(), 1);
            assert_eq!(first, second);
            assert_eq!(second, third);
        });
    }

    #[test]
    fn recent_lists_are_refreshed_once_per_interval() {
        let list = WasmToolList::default();
        let tools = Tools::default();

        run(async {
            names(&list, &tools, Reuse::Fresh, None).await;
            names(&list, &tools, Reuse::Recent, None).await;
            assert_eq!(tools.calls(), 1);
            tokio::time::advance(REFRESH_INTERVAL).await;
            names(&list, &tools, Reuse::Recent, None).await;
            names(&list, &tools, Reuse::Recent, None).await;
            assert_eq!(tools.calls(), 2);
        });
    }

    #[test]
    fn failed_refreshes_keep_an_earlier_list() {
        let list = WasmToolList::default();
        let tools = Tools::default();
        let max_age = Some(Duration::ZERO);

        run(async {
            tools.fail.store(true, Ordering::Relaxed);
            let error = list
                .get(Reuse::Fresh, || tools.list(max_age))
                .await
                .unwrap_err();
            assert_eq!(error.to_string(), "unavailable");
            list.get(Reuse::Fresh, || tools.list(max_age))
                .await
                .unwrap_err();
            assert_eq!(tools.calls(), 2);

            tools.fail.store(false, Ordering::Relaxed);
            names(&list, &tools, Reuse::Fresh, max_age).await;
            tools.fail.store(true, Ordering::Relaxed);
            let listed = names(&list, &tools, Reuse::Fresh, max_age).await;
            assert_eq!(listed, ["first", "second"]);
            assert_eq!(tools.calls(), 4);
            tokio::time::advance(
                REFRESH_INTERVAL
                    .checked_sub(Duration::from_millis(1))
                    .unwrap(),
            )
            .await;
            list.get(Reuse::Fresh, || tools.list(max_age))
                .await
                .unwrap();
            assert_eq!(tools.calls(), 4);
            tokio::time::advance(Duration::from_millis(1)).await;
            list.get(Reuse::Fresh, || tools.list(max_age))
                .await
                .unwrap();
            assert_eq!(tools.calls(), 5);
        });
    }

    #[test]
    fn calls_are_cancelled_when_no_need_waits() {
        let list = WasmToolList::default();
        let tools = Tools::default();

        run(async {
            let mut first = Box::pin(names(&list, &tools, Reuse::Fresh, None));
            let mut second = Box::pin(names(&list, &tools, Reuse::Fresh, None));
            assert!(first.as_mut().now_or_never().is_none());
            assert!(second.as_mut().now_or_never().is_none());
            drop(first);
            assert_eq!(second.await, ["first", "second"]);
            assert_eq!(tools.calls(), 1);

            list.forget();
            let mut abandoned = Box::pin(names(&list, &tools, Reuse::Fresh, None));
            assert!(abandoned.as_mut().now_or_never().is_none());
            drop(abandoned);
            names(&list, &tools, Reuse::Fresh, None).await;
            assert_eq!(tools.calls(), 3);
        });
    }

    #[test]
    fn forgotten_calls_are_not_kept() {
        let list = WasmToolList::default();
        let tools = Tools::default();

        run(async {
            let ((), stale) = future::join(
                async {
                    tokio::task::yield_now().await;
                    list.forget();
                },
                names(&list, &tools, Reuse::Fresh, None),
            )
            .await;
            assert_eq!(stale, ["first", "second"]);
            names(&list, &tools, Reuse::Fresh, None).await;
            assert_eq!(tools.calls(), 2);
        });
    }
}
