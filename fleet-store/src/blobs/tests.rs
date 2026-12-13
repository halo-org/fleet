use super::*;
use core::assert_matches;
use redb::ReadableTableMetadata as _;

const IMAGE: &[u8] = include_bytes!("../../tests/fixtures/image.png");

#[test]
fn expired_uploads_and_unclaimed_blobs_are_reclaimed() {
    let store = Store::memory().unwrap();

    futures_executor::block_on(async {
        for id in [1, 2] {
            store
                .create_upload(id, "image/png", IMAGE.len() as u64)
                .await
                .unwrap();
            store.append_upload(id, 0, IMAGE).await.unwrap();
        }
        let id = store.complete_upload(2).await.unwrap();
        store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_write()?;
                {
                    blob_records::stage(
                        &mut Records(transaction.open_table(records::RECORDS)?),
                        id.into(),
                        IMAGE.len() as u64,
                        0,
                    )?;
                    let mut table = transaction.open_table(blob_records::UPLOADS)?;
                    for id in [1, 2] {
                        let mut record = upload(&table, id)?;
                        record.expires_at = 0;
                        table.insert(id, serde_json::to_vec(&record)?.as_slice())?;
                    }
                }
                transaction.commit()?;
                Ok(())
            })
            .await
            .unwrap();

        assert_matches!(
            store.upload(1).await.unwrap_err(),
            StoreError::UploadNotFound
        );
        assert_eq!(store.get(id).await.unwrap(), None);
        assert_matches!(
            store.read(id, u64::MAX).await.unwrap_err(),
            StoreError::BlobNotFound
        );
        store
            .create_upload(3, "image/png", IMAGE.len() as u64)
            .await
            .unwrap();
        let (chunks, blobs) = store
            .worker()
            .call(|worker| {
                let transaction = worker.database.begin_read()?;
                Ok((
                    transaction.open_table(blob_records::CHUNKS)?.len()?,
                    transaction.open_table(blob_records::BYTES)?.len()?,
                ))
            })
            .await
            .unwrap();
        assert_eq!((chunks, blobs), (0, 0));
    });
}

#[test]
fn reads_detect_corruption_without_returning_partial_content() {
    let store = Store::memory().unwrap();

    futures_executor::block_on(async {
        store
            .create_upload(1, "image/png", IMAGE.len() as u64)
            .await
            .unwrap();
        store.append_upload(1, 0, IMAGE).await.unwrap();
        let id = store.complete_upload(1).await.unwrap();
        store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_write()?;
                transaction
                    .open_table(blob_records::BYTES)?
                    .insert(u128::from(id), b"corrupt".as_slice())?;
                transaction.commit()?;
                Ok(())
            })
            .await
            .unwrap();

        assert_matches!(
            store.read(id, u64::MAX).await.unwrap_err(),
            StoreError::InvalidBlob
        );
    });
}
