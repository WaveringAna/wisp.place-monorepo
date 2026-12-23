//! Read-only checks against the public network: real DNS, TLS and a real PDS.
//! Run with `WISP_AT_LIVE_TEST=1`; otherwise this passes without doing anything.
use wisp_at::{At, Lookup, RepoProbe, SiteState};
use wisp_runtime::{Env, Runtime};

const HANDLE: &str = "bsky.app";
const DID: &str = "did:plc:z72i7hdynmk6r22z27h6tvur";
const NO_SITE: &str = "wisp-at-live-test";

#[tokio::test]
async fn reads_a_public_account() {
    if std::env::var("WISP_AT_LIVE_TEST").as_deref() != Ok("1") {
        return;
    }
    let rt = Runtime::new(Env::new(), true).await.unwrap();
    let at = At::firehose(&rt).unwrap();
    assert_eq!(at.resolve_did(HANDLE).await.as_deref(), Some(DID));
    let pds = at.pds(DID, None).await.unwrap().unwrap();
    assert!(pds.endpoint.starts_with("https://"));
    at.resolve_atproto_key(DID, false).await.unwrap();

    let site = at.site_record(DID, NO_SITE, None).await.unwrap();
    assert_eq!(site, Lookup::Absent { confirmed: true });
    let settings = at.settings_record(DID, NO_SITE, Some(&pds), None).await;
    assert_eq!(settings.unwrap(), Lookup::Absent { confirmed: true });
    assert_eq!(at.lookup_site(DID, NO_SITE).await, SiteState::Absent);
    let gone = RepoProbe::RecordAbsent {
        pds: pds.advertised,
    };
    assert_eq!(at.probe_repo(DID, NO_SITE, None).await, gone);
    assert_eq!(at.list_sites(DID, None).await.unwrap(), []);
}
