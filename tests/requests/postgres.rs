use loco_rs::testing::db::{PostgresTest, TestSupport};
use sqlx_migrate::{Postgres, migrate::MigrateDatabase};

pub(crate) async fn create(base_uri: &str) -> String {
    let database = PostgresTest::new(base_uri).expect("prepare test database URI");
    let uri = database.get_connection_str().to_owned();
    Postgres::create_database(&uri)
        .await
        .expect("create test database");
    uri
}

pub(crate) async fn drop(uri: &str) {
    Postgres::drop_database(uri)
        .await
        .expect("drop test database");
}
