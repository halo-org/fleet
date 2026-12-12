use crate::{
    Store, StoreError,
    usage_records::{self, UsageRecord},
};
use fleet_core::ModelProvenance;
use fleet_kit::{
    UsageDimension, UsageInterval, UsageKind, UsageLedger, UsageModel, UsageQuery, UsageTotal,
};
use redb::ReadableDatabase as _;
use std::collections::BTreeMap;

const DAY: i128 = 86_400_000;

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Group {
    start: Option<u64>,
    model: Option<Model>,
    role: Option<String>,
    kind: Option<UsageKind>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Model {
    Unknown,
    Known(String, String),
}

impl UsageLedger for Store {
    type Error = StoreError;

    async fn usage(&self, query: &UsageQuery) -> Result<Vec<UsageTotal>, StoreError> {
        let query = query.clone();
        self.worker()
            .call(move |worker| {
                let transaction = worker.database.begin_read()?;
                let usage = transaction.open_table(usage_records::USAGE)?;
                let from = (u64::from(query.from), None, "", 0);
                let until = (u64::from(query.until), None, "", 0);
                let mut totals = BTreeMap::<Group, UsageRecord>::new();
                for entry in usage.range(from..until)? {
                    let (key, value) = entry?;
                    let (hour, model, role, kind) = key.value();
                    let kind = usage_kind(kind)?;
                    let group = Group {
                        start: query.interval.map(|interval| start(hour, interval)),
                        model: query.group_by.contains(&UsageDimension::Model).then(|| {
                            model.map_or(Model::Unknown, |(provider, model)| {
                                Model::Known(provider.into(), model.into())
                            })
                        }),
                        role: query
                            .group_by
                            .contains(&UsageDimension::Role)
                            .then(|| role.into()),
                        kind: query
                            .group_by
                            .contains(&UsageDimension::Kind)
                            .then_some(kind),
                    };
                    totals
                        .entry(group)
                        .or_default()
                        .add(&serde_json::from_slice(value.value())?);
                }
                Ok(totals
                    .into_iter()
                    .map(|(group, record)| total(group, &record))
                    .collect())
            })
            .await
    }
}

/// Returns the start of the interval containing an hour.
fn start(hour: u64, interval: UsageInterval) -> u64 {
    match interval {
        UsageInterval::Hour => hour,
        UsageInterval::Day { utc_offset } => {
            let offset = i128::from(utc_offset).saturating_mul(60_000);
            let local = i128::from(hour).saturating_add(offset);
            let midnight = local.saturating_sub(local.rem_euclid(DAY));
            u64::try_from(midnight.saturating_sub(offset)).unwrap_or(0)
        }
    }
}

fn usage_kind(kind: u8) -> Result<UsageKind, StoreError> {
    match kind {
        usage_records::MODEL_RESPONSE => Ok(UsageKind::ModelResponse),
        usage_records::COMPACTION => Ok(UsageKind::Compaction),
        _ => Err(StoreError::Encoding(serde::de::Error::custom(
            "usage kind is invalid",
        ))),
    }
}

fn total(group: Group, record: &UsageRecord) -> UsageTotal {
    UsageTotal {
        start: group.start.map(Into::into),
        model: group.model.map(|model| match model {
            Model::Unknown => UsageModel::Unknown,
            Model::Known(provider_id, model_id) => UsageModel::Known(ModelProvenance {
                provider_id,
                model_id,
            }),
        }),
        role: group.role.map(Into::into),
        kind: group.kind,
        input: record.input,
        output: record.output,
        cache_read: record.cache_read,
        cache_write: record.cache_write,
        requests: record.requests,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{data, usage_records::HOUR};
    use core::assert_matches;
    use std::collections::BTreeSet;

    const MIDNIGHT: u64 = 1_765_152_000_000;

    async fn record(store: &Store, model: Option<data::ModelProvenance>, times: &[u64]) {
        let times = times.to_vec();
        store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_write()?;
                for now in times {
                    usage_records::record(
                        &transaction,
                        now,
                        model.as_ref(),
                        "role",
                        usage_records::MODEL_RESPONSE,
                        &data::ModelUsage {
                            input: 10,
                            output: 1,
                            cache_read: 4,
                            cache_write: 2,
                            context: None,
                        },
                    )?;
                }
                transaction.commit()?;
                Ok(())
            })
            .await
            .unwrap();
    }

    async fn requests(
        store: &Store,
        from: u64,
        until: u64,
        interval: UsageInterval,
    ) -> Vec<(u64, u64)> {
        let query = UsageQuery {
            from: from.into(),
            until: until.into(),
            group_by: BTreeSet::new(),
            interval: Some(interval),
        };
        store
            .usage(&query)
            .await
            .unwrap()
            .into_iter()
            .map(|total| (total.start.unwrap().into(), total.requests))
            .collect()
    }

    #[test]
    fn hours_merge_usage_until_their_end() {
        let store = Store::memory().unwrap();

        futures_executor::block_on(async {
            record(
                &store,
                None,
                &[MIDNIGHT, MIDNIGHT + HOUR - 1, MIDNIGHT + HOUR],
            )
            .await;
            let totals = store
                .usage(&UsageQuery {
                    from: 0.into(),
                    until: u64::MAX.into(),
                    group_by: BTreeSet::new(),
                    interval: Some(UsageInterval::Hour),
                })
                .await
                .unwrap();

            assert_eq!(
                totals,
                [
                    UsageTotal {
                        start: Some(MIDNIGHT.into()),
                        model: None,
                        role: None,
                        kind: None,
                        input: 20,
                        output: 2,
                        cache_read: 8,
                        cache_write: 4,
                        requests: 2,
                    },
                    UsageTotal {
                        start: Some((MIDNIGHT + HOUR).into()),
                        model: None,
                        role: None,
                        kind: None,
                        input: 10,
                        output: 1,
                        cache_read: 4,
                        cache_write: 2,
                        requests: 1,
                    },
                ]
            );
        });
    }

    #[test]
    fn ranges_select_the_hours_starting_within_them() {
        let store = Store::memory().unwrap();

        futures_executor::block_on(async {
            let hours = [MIDNIGHT, MIDNIGHT + HOUR, MIDNIGHT + 2 * HOUR];
            record(&store, None, &hours).await;
            record(
                &store,
                Some(data::ModelProvenance {
                    provider_id: "openai".into(),
                    model_id: "gpt-5".into(),
                }),
                &hours,
            )
            .await;

            assert_eq!(
                requests(
                    &store,
                    MIDNIGHT + 1,
                    MIDNIGHT + 2 * HOUR,
                    UsageInterval::Hour
                )
                .await,
                [(MIDNIGHT + HOUR, 2)]
            );
            assert_eq!(
                requests(
                    &store,
                    MIDNIGHT,
                    MIDNIGHT + 2 * HOUR + 1,
                    UsageInterval::Hour
                )
                .await,
                [
                    (MIDNIGHT, 2),
                    (MIDNIGHT + HOUR, 2),
                    (MIDNIGHT + 2 * HOUR, 2)
                ]
            );
            assert_eq!(
                requests(&store, MIDNIGHT, MIDNIGHT, UsageInterval::Hour).await,
                []
            );
        });
    }

    #[test]
    fn days_start_at_local_midnight() {
        let store = Store::memory().unwrap();
        let day = 24 * HOUR;
        let india = 330 * 60_000;

        futures_executor::block_on(async {
            record(
                &store,
                None,
                &[
                    MIDNIGHT + 4 * HOUR,
                    MIDNIGHT + 5 * HOUR,
                    MIDNIGHT + 18 * HOUR,
                    MIDNIGHT + 19 * HOUR,
                ],
            )
            .await;

            assert_eq!(
                requests(&store, 0, u64::MAX, UsageInterval::Day { utc_offset: 0 }).await,
                [(MIDNIGHT, 4)]
            );
            assert_eq!(
                requests(&store, 0, u64::MAX, UsageInterval::Day { utc_offset: -300 }).await,
                [(MIDNIGHT - day + 5 * HOUR, 1), (MIDNIGHT + 5 * HOUR, 3)]
            );
            assert_eq!(
                requests(&store, 0, u64::MAX, UsageInterval::Day { utc_offset: 330 }).await,
                [(MIDNIGHT - india, 3), (MIDNIGHT + day - india, 1)]
            );
        });
    }

    #[test]
    fn invalid_kinds_fail_every_query() {
        let store = Store::memory().unwrap();

        futures_executor::block_on(async {
            store
                .worker()
                .call(|worker| {
                    let transaction = worker.database.begin_write()?;
                    transaction.open_table(usage_records::USAGE)?.insert(
                        &(MIDNIGHT, None, "role", 0),
                        br#"{"input":10,"output":1,"cache_read":4,"cache_write":2,"requests":1}"#
                            .as_slice(),
                    )?;
                    transaction.commit()?;
                    Ok(())
                })
                .await
                .unwrap();

            for group_by in [BTreeSet::new(), BTreeSet::from([UsageDimension::Kind])] {
                let query = UsageQuery {
                    from: 0.into(),
                    until: u64::MAX.into(),
                    group_by,
                    interval: None,
                };
                let error = store.usage(&query).await.unwrap_err();
                assert_matches!(error, StoreError::Encoding(_));
            }
        });
    }

    #[test]
    fn databases_without_usage_record_it_once_reopened() {
        let path =
            std::env::temp_dir().join(format!("fleet-usage-format-{}.redb", std::process::id()));

        let requests = futures_executor::block_on(async {
            Store::open(&path)
                .unwrap()
                .worker()
                .call(|worker| {
                    let transaction = worker.database.begin_write()?;
                    transaction.delete_table(usage_records::USAGE)?;
                    transaction.commit()?;
                    Ok(())
                })
                .await
                .unwrap();
            let store = Store::open(&path).unwrap();
            record(&store, None, &[MIDNIGHT]).await;
            requests(&store, 0, u64::MAX, UsageInterval::Hour).await
        });

        std::fs::remove_file(path).unwrap();
        assert_eq!(requests, [(MIDNIGHT, 1)]);
    }
}
