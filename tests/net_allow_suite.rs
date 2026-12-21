//! Own process: the allowlist is set once per process.
use deskdive::{
    config::{AppConfig, EnvFileStore},
    diagnostics::{ProbeFailure, probe},
    models::routing::build_models_for_app,
};

#[tokio::test]
async fn unlisted_hosts_are_refused_before_any_connection() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("deskdive.toml");
    let config = |host: &str| {
        format!(
            "version=1\n[control]\nnetwork_allowlist=[\"{host}\"]\n[routing]\nbrain=\"far\"\nspeech=\"disabled\"\n\
             [providers.far]\nkind=\"openai\"\nmodel=\"m\"\nendpoint=\"https://far.invalid/v1\"\n"
        )
    };
    std::fs::write(&file, config("https://far.invalid")).unwrap();
    assert!(AppConfig::from_file(&file).is_err(), "a URL is not a host");

    std::fs::write(&file, config("api.anthropic.com")).unwrap();
    let app = AppConfig::from_file(&file).unwrap();
    let store = EnvFileStore::new(dir.path().join("env"));
    std::fs::write(dir.path().join("env"), "OPENAI_API_KEY=dummy\n").unwrap();
    let error = build_models_for_app(&app, &store).err().unwrap();
    assert!(error.to_string().contains("network_allowlist"), "{error}");

    // `.invalid` never resolves, so a DNS failure would mean the check was skipped.
    let far = "https://far.invalid/v1".parse().unwrap();
    assert!(matches!(probe(&far).await, Err(ProbeFailure::Endpoint)));
}
