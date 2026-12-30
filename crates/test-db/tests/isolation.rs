use zap_stream_test_db::TestDb;

async fn data_dir(db: &TestDb) -> String {
    sqlx::query_scalar("select @@datadir")
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn databases_share_a_server_and_not_their_tables() {
    let a = TestDb::new().await;
    let b = TestDb::new().await;
    assert_eq!(data_dir(&a).await, data_dir(&b).await);

    sqlx::query("create table t (id int)")
        .execute(&a.pool)
        .await
        .unwrap();
    let select = "select * from t";
    assert!(sqlx::query(select).execute(&a.pool).await.is_ok());
    assert!(sqlx::query(select).execute(&b.pool).await.is_err());
}
