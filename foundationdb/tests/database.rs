mod common;

#[tokio::test]
async fn test_status() -> foundationdb::FdbResult<()> {
    let db = common::database().await?;
    // fdb_database_get_client_status exists from libfdb_c 7.3: with an older
    // library the crate still loads, and only this call is refused.
    if foundationdb::api::get_max_api_version() < 730 {
        let code = db.get_client_status().await.map(|_| ()).unwrap_err().code();
        assert_eq!(code, 2108, "unsupported_operation expected");
        return Ok(());
    }
    let status = db.get_client_status().await?;

    let status =
        std::str::from_utf8(status.as_ref()).expect("could not find any utf-8 bytes to read");
    assert!(
        status.contains("Healthy"),
        "Could not find healthy in '{status}'"
    );

    Ok(())
}

#[tokio::test]
async fn test_get_main_thread_busyness() -> foundationdb::FdbResult<()> {
    if !common::fdb_at_least(700) {
        return Ok(());
    }
    let db = common::database().await?;

    let busyness = db
        .get_main_thread_busyness()
        .await
        .expect("could not get busyness");
    assert!(
        busyness == 0.0,
        "{}",
        format!("non-zero thread busyness: {busyness}")
    );
    Ok(())
}

#[tokio::test]
async fn test_selected_api_version() -> foundationdb::FdbResult<()> {
    let _db = common::database().await?;
    // The tests never select a version, so the crate selected its default.
    assert_eq!(
        foundationdb::api::get_selected_api_version(),
        Some(foundationdb::api::get_default_api_version())
    );
    Ok(())
}
