#![cfg(test)]

use tokio_postgres::Row;

use crate::connection::{PostgresFixture, RandomDatabaseName};
use crate::seed::FixtureSeed;
use crate::tests::{connect_client, fixture_scalar, postgres_url};

const FIRST: &[u8] = include_bytes!("../../fixtures/discovery-skills/first.zip");
const UNNAMED: &[u8] = include_bytes!("../../fixtures/discovery-skills/unnamed.zip");

async fn provision(document: &str) -> PostgresFixture {
    let seed: FixtureSeed = serde_json::from_str(document).unwrap();
    PostgresFixture::provision_with_name_generator(
        Some(&postgres_url()),
        &seed,
        &mut RandomDatabaseName,
    )
    .resolve()
    .await
    .unwrap()
}

async fn skills(document: &str) -> Vec<Row> {
    let fixture = provision(document).await;
    let (client, mut driver) = connect_client(&fixture.options.url).await;
    let rows = client.query(
        r#"SELECT *, (extract(epoch FROM created_at - timestamp '2025-01-01') * 1000)::bigint AS elapsed,
           updated_at = timestamp '2025-01-02' AS fixed_update, metadata = '{}'::jsonb AS empty_metadata
           FROM "LiteLLM_SkillsTable" ORDER BY created_at"#, &[],
    ).await.unwrap();
    drop(client);
    driver.join_next().await.unwrap().unwrap();
    fixture.close_async().await.unwrap();
    rows
}

#[tokio::test]
async fn discovery_seed_contract() {
    let absent = provision("{}").await;
    let missing: bool = fixture_scalar(
        &absent,
        r#"SELECT to_regclass('"LiteLLM_SkillsTable"') IS NULL"#,
    )
    .await;
    absent.close_async().await.unwrap();
    assert!(missing);
    assert!(skills(r#"{"discovery_skills":"empty"}"#).await.is_empty());

    let rows = skills(r#"{"discovery_skills":"catalog"}"#).await;
    assert_rows(&rows, CATALOG.into_iter());
    let boundary = skills(r#"{"discovery_skills":"limit"}"#).await;
    let expected = (0_u16..=1_000).map(|number| {
        (
            format!("discovery-limit-{number:04}"),
            "alice",
            None,
            None,
            Some(UNNAMED),
        )
    });
    assert_rows(&boundary, expected);
}

fn assert_common(row: &Row, position: i64, owner: &str) {
    assert_eq!(
        row.get::<_, i64>("elapsed"),
        position.checked_mul(1_000).unwrap()
    );
    assert!(row.get::<_, bool>("fixed_update"));
    assert_eq!(row.get::<_, &str>("created_by"), owner);
    assert_eq!(row.get::<_, &str>("updated_by"), owner);
    assert_eq!(row.get::<_, &str>("source"), "custom");
    assert!(row.get::<_, bool>("empty_metadata"));
    assert_eq!(row.get::<_, Option<&str>>("instructions"), None);
    assert_eq!(row.get::<_, Option<&str>>("latest_version"), None);
    assert_eq!(row.get::<_, Option<&str>>("file_name"), None);
    assert_eq!(row.get::<_, Option<&str>>("file_type"), None);
}

const SECOND: &[u8] = include_bytes!("../../fixtures/discovery-skills/second.zip");
const THIRD: &[u8] = include_bytes!("../../fixtures/discovery-skills/third.zip");
const PUNCTUATION: &[u8] = include_bytes!("../../fixtures/discovery-skills/punctuation.zip");
const LONG: &[u8] = include_bytes!("../../fixtures/discovery-skills/long.zip");
const MISSING: &[u8] = include_bytes!("../../fixtures/discovery-skills/no-manifest.zip");
type ExpectedRow<Id> = (
    Id,
    &'static str,
    Option<&'static str>,
    Option<&'static str>,
    Option<&'static [u8]>,
);
const CATALOG: [ExpectedRow<&str>; 10] = [
    (
        "first",
        "alice",
        Some("First title"),
        Some("Overridden"),
        Some(FIRST),
    ),
    ("no-content", "bob", None, None, None),
    ("title", "alice", Some("Title Only"), None, Some(UNNAMED)),
    (
        "second",
        "bob",
        Some("Second title"),
        Some(" Stored text "),
        Some(SECOND),
    ),
    (
        "invalid",
        "alice",
        None,
        None,
        Some(b"plain upload".as_slice()),
    ),
    ("id-only", "bob", None, None, Some(UNNAMED)),
    ("third", "alice", None, None, Some(THIRD)),
    ("!!!", "bob", Some("..."), None, Some(PUNCTUATION)),
    ("no-manifest", "alice", None, None, Some(MISSING)),
    ("long", "bob", None, None, Some(LONG)),
];

fn assert_rows<Id, Rows>(rows: &[Row], expected: Rows)
where
    Id: AsRef<str>,
    Rows: ExactSizeIterator<Item = ExpectedRow<Id>>,
{
    assert_eq!(rows.len(), expected.len());
    let mut total = 0_usize;
    for (position, (row, (id, owner, title, description, bytes))) in
        rows.iter().zip(expected).enumerate()
    {
        assert_common(row, i64::try_from(position).unwrap(), owner);
        assert_eq!(row.get::<_, &str>("skill_id"), id.as_ref());
        assert_eq!(row.get::<_, Option<&str>>("display_title"), title);
        assert_eq!(row.get::<_, Option<&str>>("description"), description);
        let upload = row.get::<_, Option<&[u8]>>("file_content");
        assert_eq!(upload, bytes);
        let size = upload.map_or(0, <[u8]>::len);
        assert!(size < 0x0001_0000);
        total = total.checked_add(size).unwrap();
    }
    assert!(total < 0x0010_0000);
}

#[tokio::test]
async fn discovery_seed_isolation() {
    let catalog = r#"{"discovery_skills":"catalog"}"#;
    let first = provision(catalog).await;
    let second = provision(catalog).await;
    let deleted: Vec<u8> = fixture_scalar(
        &first,
        r#"DELETE FROM "LiteLLM_SkillsTable" WHERE skill_id = 'first' RETURNING file_content"#,
    )
    .await;
    let remaining: Vec<u8> = fixture_scalar(
        &second,
        r#"SELECT file_content FROM "LiteLLM_SkillsTable" WHERE skill_id = 'first'"#,
    )
    .await;
    first.close_async().await.unwrap();
    second.close_async().await.unwrap();
    assert_eq!(deleted, FIRST);
    assert_eq!(remaining, FIRST);
}
