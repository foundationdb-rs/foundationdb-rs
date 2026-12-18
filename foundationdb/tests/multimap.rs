// Copyright 2024 foundationdb-rs developers
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

mod common;

#[cfg(feature = "recipes-multimap")]
mod multimap_tests {
    use foundationdb::{
        Database,
        recipes::multimap::{Multimap, MultimapError},
        tuple::Subspace,
    };

    async fn setup<K, V>(db: &Database, test_name: &str) -> Result<Multimap<K, V>, MultimapError>
    where
        K: foundationdb::tuple::TuplePack,
        V: foundationdb::tuple::TuplePack + for<'de> foundationdb::tuple::TupleUnpack<'de>,
    {
        let subspace = Subspace::all().subspace(&("multimap_tests", test_name));
        let (from, to) = subspace.range();
        let (from_ref, to_ref) = (&from, &to);
        db.run(|txn, _| async move {
            txn.clear_range(from_ref, to_ref);
            Ok::<_, MultimapError>(())
        })
        .await?;
        Ok(Multimap::new(subspace))
    }

    #[tokio::test]
    async fn add_get_and_counts() -> Result<(), MultimapError> {
        let db = crate::common::database().await?;
        let map: Multimap<String, i64> = setup(&db, "add_get_and_counts").await?;
        let map = &map;
        let a = "a".to_string();
        let b = "b".to_string();
        let (a, b) = (&a, &b);

        db.run(|txn, _| async move {
            map.add(&txn, a, &3);
            map.add(&txn, a, &1);
            map.add(&txn, a, &3);
            map.add_many(&txn, a, &2, 5);
            map.add_many(&txn, a, &7, 0);
            map.add(&txn, b, &-1);
            Ok::<_, MultimapError>(())
        })
        .await?;

        let (values, counts, b_values, missing) = db
            .run(|txn, _| async move {
                Ok::<_, MultimapError>((
                    map.get(&txn, a).await?,
                    map.get_counts(&txn, a).await?,
                    map.get(&txn, b).await?,
                    map.get(&txn, &"missing".to_string()).await?,
                ))
            })
            .await?;
        assert_eq!(values, vec![1, 2, 3]);
        assert_eq!(counts, vec![(1, 1), (2, 5), (3, 2)]);
        assert_eq!(b_values, vec![-1]);
        assert!(missing.is_empty());

        let (c3, c7, has3, has7) = db
            .run(|txn, _| async move {
                Ok::<_, MultimapError>((
                    map.count(&txn, a, &3).await?,
                    map.count(&txn, a, &7).await?,
                    map.contains(&txn, a, &3).await?,
                    map.contains(&txn, a, &7).await?,
                ))
            })
            .await?;
        assert_eq!((c3, c7, has3, has7), (2, 0, true, false));
        Ok(())
    }

    #[tokio::test]
    async fn remove_decrements_then_clears() -> Result<(), MultimapError> {
        let db = crate::common::database().await?;
        let map: Multimap<u64, String> = setup(&db, "remove_decrements_then_clears").await?;
        let map = &map;
        let x = "x".to_string();
        let x = &x;

        db.run(|txn, _| async move {
            map.add_many(&txn, &1, x, 2);
            Ok::<_, MultimapError>(())
        })
        .await?;

        for expected in [1u64, 0] {
            let (removed, count) = db
                .run(|txn, _| async move {
                    let removed = map.remove(&txn, &1, x).await?;
                    Ok::<_, MultimapError>((removed, map.count(&txn, &1, x).await?))
                })
                .await?;
            assert!(removed);
            assert_eq!(count, expected);
        }

        // The pair is gone, not stored with a zero count.
        let (removed, contains, raw) = db
            .run(|txn, _| async move {
                let raw = txn
                    .get(&map.subspace().subspace(&1u64).pack(x), false)
                    .await?;
                Ok::<_, MultimapError>((
                    map.remove(&txn, &1, x).await?,
                    map.contains(&txn, &1, x).await?,
                    raw.is_some(),
                ))
            })
            .await?;
        assert!(!removed);
        assert!(!contains);
        assert!(!raw);
        Ok(())
    }

    #[tokio::test]
    async fn remove_all_and_clear() -> Result<(), MultimapError> {
        let db = crate::common::database().await?;
        let map: Multimap<(String, u32), String> = setup(&db, "remove_all_and_clear").await?;
        let map = &map;
        let k1 = ("k".to_string(), 1);
        let k2 = ("k".to_string(), 2);
        let (k1, k2) = (&k1, &k2);
        let (v1, v2) = (&"v1".to_string(), &"v2".to_string());

        db.run(|txn, _| async move {
            map.add_many(&txn, k1, v1, 3);
            map.add(&txn, k1, v2);
            map.add(&txn, k2, v1);
            Ok::<_, MultimapError>(())
        })
        .await?;

        let after_remove_all = db
            .run(|txn, _| async move {
                map.remove_all(&txn, k1, v1);
                map.get(&txn, k1).await
            })
            .await?;
        assert_eq!(after_remove_all, vec!["v2".to_string()]);

        let (k1_values, k2_values) = db
            .run(|txn, _| async move {
                map.clear(&txn, k1);
                Ok::<_, MultimapError>((map.get(&txn, k1).await?, map.get(&txn, k2).await?))
            })
            .await?;
        assert!(k1_values.is_empty());
        assert_eq!(k2_values, vec!["v1".to_string()]);
        Ok(())
    }

    #[tokio::test]
    async fn many_values_span_several_batches() -> Result<(), MultimapError> {
        let db = crate::common::database().await?;
        let map: Multimap<String, u32> = setup(&db, "many_values").await?;
        let map = &map;
        let key = &"big".to_string();

        db.run(|txn, _| async move {
            for i in 0..5_000u32 {
                map.add(&txn, key, &i);
            }
            Ok::<_, MultimapError>(())
        })
        .await?;

        let values = db
            .run(|txn, _| async move { map.get(&txn, key).await })
            .await?;
        assert_eq!(values, (0..5_000).collect::<Vec<_>>());
        Ok(())
    }

    #[tokio::test]
    async fn wrong_value_type_is_a_pack_error() -> Result<(), MultimapError> {
        let db = crate::common::database().await?;
        let ints: Multimap<String, i64> = setup(&db, "wrong_value_type").await?;
        let strings: Multimap<String, String> = Multimap::new(ints.subspace().clone());
        let (ints, strings) = (&ints, &strings);
        let key = &"k".to_string();

        db.run(|txn, _| async move {
            ints.add(&txn, key, &1);
            Ok::<_, MultimapError>(())
        })
        .await?;

        let result = db
            .run(|txn, _| async move { strings.get(&txn, key).await })
            .await;
        assert!(matches!(result, Err(MultimapError::PackError(_))));
        Ok(())
    }
}
