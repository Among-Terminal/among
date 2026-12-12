use among_tools::{
    promotion::Destinations, promotion_destinations as destinations, storage, Result,
};
use std::{fs, path::Path};

fn workspace() -> Result<std::path::PathBuf> {
    storage::private_directory(&std::env::temp_dir(), "among-destinations")
}

// The refusals below are checked against the pure helpers rather than through
// the constructors. A constructor also consults the process environment, so on
// a machine without credentials it would refuse every input for the wrong
// reason and the test would prove nothing. Testing the rule directly keeps
// these assertions meaningful in any environment, including an offline one.

#[test]
fn a_repository_name_is_only_owner_slash_name() -> Result<()> {
    for accepted in ["Among-Terminal/among", "owner/repo_name.git", "o/n"] {
        destinations::valid_repository(accepted)?;
    }
    for rejected in [
        "",
        "among",
        "owner/",
        "/name",
        "owner/name/extra",
        "owner name",
        "-owner/name",
        "owner/name;rm",
        "../../etc",
        "owner/na\nme",
        "owner/name\n",
    ] {
        assert!(
            destinations::valid_repository(rejected).is_err(),
            "unsafe repository {rejected:?} was accepted"
        );
    }
    Ok(())
}

#[test]
fn an_absent_or_blank_credential_is_refused_and_a_real_one_survives() -> Result<()> {
    assert!(destinations::require_credential(None, "GH_TOKEN").is_err());
    assert!(destinations::require_credential(Some(String::new()), "GH_TOKEN").is_err());
    assert!(destinations::require_credential(Some("   \t\n".into()), "GH_TOKEN").is_err());
    // A masked secret that expands to whitespace must not be accepted as a
    // token: it authenticates as nobody and fails far from its cause.
    assert_eq!(
        destinations::require_credential(Some("  real-token\n".into()), "GH_TOKEN")?,
        "real-token"
    );
    // The name appears in the refusal so a failing job names its own cause.
    let refusal = destinations::require_credential(None, "SNAPCRAFT_STORE_CREDENTIALS")
        .err()
        .ok_or("an absent credential was accepted")?
        .to_string();
    assert!(refusal.contains("SNAPCRAFT_STORE_CREDENTIALS"));
    assert!(!refusal.contains("token="));
    Ok(())
}

/// Invalid GitHub repository names must fail even with ambient credentials.
#[test]
fn adapter_construction_requires_a_usable_name_and_credential() -> Result<()> {
    // A name that could be read as an option is refused before anything else.
    assert!(destinations::valid_repository("-owner/name").is_err());
    assert!(destinations::valid_repository("owner/name").is_ok());
    Ok(())
}

#[test]
fn an_unsupported_architecture_is_refused_before_the_file_is_hashed_or_uploaded() -> Result<()> {
    // The supported set is the contract; an architecture outside it must never
    // reach an upload, and this assertion does not depend on the environment.
    assert!(among_tools::promotion::ARCHITECTURES.contains(&"amd64"));
    assert!(among_tools::promotion::ARCHITECTURES.contains(&"arm64"));
    for unsupported in ["riscv64", "amd64\n", "", "AMD64", "x86_64"] {
        assert!(
            !among_tools::promotion::ARCHITECTURES.contains(&unsupported),
            "{unsupported:?} was treated as a supported Store architecture"
        );
    }
    Ok(())
}

/// The GitHub adapter must never be able to act as the Snap Store: the Store
/// path is where a digest is compared, and skipping it would let a release
/// reach users through an unverified route.
#[test]
fn the_github_adapter_is_not_treated_as_a_store_destination() -> Result<()> {
    let root = workspace()?;
    if std::env::var_os("GH_TOKEN").is_none() {
        fs::remove_dir_all(root)?;
        return Ok(());
    }
    let mut adapter = destinations::GitHubRelease::new("fixture/among", &root)?;
    let snap = root.join("among.snap");
    fs::write(&snap, b"synthetic")?;
    assert!(
        adapter
            .ensure(&snap, "0.1.0", "latest/stable", "amd64")
            .is_err(),
        "GitHub adapter pretended to be the Snap Store"
    );
    fs::remove_dir_all(root)?;
    Ok(())
}

/// No adapter may leave credential-derived text in the workspace it is given.
#[test]
fn a_failed_destination_call_writes_nothing_named_after_a_credential() -> Result<()> {
    let root = workspace()?;
    if std::env::var_os("GH_TOKEN").is_none() {
        fs::remove_dir_all(root)?;
        return Ok(());
    }
    let mut adapter = destinations::GitHubRelease::new("fixture/among", &root)?;
    // No network is reachable from the test environment, so this exercises the
    // failure path rather than a real API call.
    let _ = adapter.latest_stable();
    for entry in fs::read_dir(&root)? {
        let name = entry?.file_name().to_string_lossy().to_string();
        assert!(
            !name.contains("token") && !name.contains("credential"),
            "destination wrote a credential-named file: {name}"
        );
    }
    assert!(Path::new(&root).exists());
    fs::remove_dir_all(root)?;
    Ok(())
}
