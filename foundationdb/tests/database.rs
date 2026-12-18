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

#[tokio::test]
async fn test_get_client_version() -> foundationdb::FdbResult<()> {
    let _db = common::database().await?;
    let version = foundationdb::api::get_client_version()?;
    // "<release>,<source hash>,<protocol>", the release being the one of the
    // maximum API version: 7.4.x for 740.
    let release = version.split(',').next().unwrap_or_default();
    let max = foundationdb::api::get_max_api_version();
    let expected = format!("{}.{}.", max / 100, (max / 10) % 10);
    assert!(
        release.starts_with(&expected),
        "client version '{version}' does not match API version {max}"
    );
    Ok(())
}

#[tokio::test]
async fn test_get_server_protocol() -> foundationdb::FdbResult<()> {
    if !common::fdb_at_least(700) {
        return Ok(());
    }
    let db = common::database().await?;
    let protocol = db.get_server_protocol(None).await?;
    // Protocol versions are 0x0FDB00B0XYZ00000 for release X.Y.Z, the top
    // bits carrying flags, and the client version string ends with the
    // protocol of the client, which talks to a cluster of its release in tests.
    const VERSION_MASK: u64 = 0x0FFF_FFFF_FFF0_0000;
    let client = foundationdb::api::get_client_version()?;
    let client_protocol = client.rsplit(',').next().unwrap_or_default();
    let client_protocol = u64::from_str_radix(client_protocol, 16).expect("hex protocol");
    assert_eq!(
        protocol & VERSION_MASK,
        client_protocol & VERSION_MASK,
        "server protocol {protocol:#x}, client version '{client}'"
    );

    // With the current protocol as expected version, the future only
    // resolves on an upgrade: it must still be pending.
    let waiting = db.get_server_protocol(Some(protocol));
    let timeout = tokio::time::timeout(std::time::Duration::from_millis(500), waiting).await;
    assert!(timeout.is_err(), "resolved without a protocol change");
    Ok(())
}

#[tokio::test]
async fn test_from_connection_string() -> foundationdb::FdbResult<()> {
    let path = foundationdb::default_config_path();
    let connection_string = std::fs::read_to_string(path).expect("read the cluster file");
    let connection_string = connection_string.trim();
    let result = foundationdb::Database::from_connection_string(connection_string);
    if !common::fdb_at_least(730) {
        assert_eq!(result.map(|_| ()).unwrap_err().code(), 2108);
        return Ok(());
    }
    let db = result?;
    db.run(|trx, _| async move {
        trx.set(b"test-from-connection-string", b"value");
        Ok::<(), foundationdb::FdbBindingError>(())
    })
    .await
    .expect("write through a database opened from a connection string");
    let value = db
        .create_trx()?
        .get(b"test-from-connection-string", false)
        .await?;
    assert_eq!(value.as_deref(), Some(&b"value"[..]));

    let nul = foundationdb::Database::from_connection_string("test:test@127.0.0.1\0:4500");
    assert_eq!(nul.map(|_| ()).unwrap_err().code(), 2104);
    Ok(())
}
