//! Offline admission checks for Snap build records and their sources.

use crate::{promotion, Result};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// The protected branch every published commit must already be on.
const MAIN_REF: &str = "refs/remotes/origin/main";

/// Everything a publication needs before any endpoint is contacted.
///
/// This runs the checks that do not require credentials, so a run that cannot
/// possibly succeed is refused before a release is created: provenance, source
/// delivery, packaged identity and the checkout identity are all validated
/// before `promote` is called.
pub fn preflight(
    record: &Value,
    gates: &Value,
    assets: &BTreeMap<String, PathBuf>,
    approved: bool,
    source_root: &Path,
) -> Result<()> {
    promotion::validate(record, gates, assets, approved)?;
    let groups = promotion::artifact_groups(record)?;
    let nightly = promotion::is_nightly(record);
    let tag = record["tag"]
        .as_str()
        .ok_or("promotion record has no tag")?;
    let source = record["source_sha"]
        .as_str()
        .ok_or("promotion record has no source")?;
    if nightly {
        // A nightly may only be built from a commit already on the protected
        // main line; otherwise an unreviewed commit could reach the edge channel.
        crate::release_policy::git(
            source_root,
            &["merge-base", "--is-ancestor", "--", source, MAIN_REF],
        )?;
    } else {
        // For a stable release the whole provenance must be derived from the
        // protected checkout: the tag must resolve to a full commit, that
        // commit must be on main, and the manifests at that commit must carry
        // the released version. `stable` re-derives the record from those
        // facts, so a record that merely claims them is refused. The derived
        // record has no `mode`, exactly like a genuine stable record, so the
        // two are compared as they are.
        let derived = crate::release_policy::stable(
            source_root,
            tag,
            MAIN_REF,
            &assets.values().cloned().collect::<Vec<_>>(),
            None,
            record.get("architectures"),
        )?;
        if &derived != record {
            return Err("stable provenance differs from protected Git source".into());
        }
    }
    for (architecture, group) in &groups {
        let snap = assets
            .get(&group.snap)
            .ok_or("promotion record names a Snap that was not supplied")?;
        // The packaged identity must be read from the artifact. A filename or a
        // record field is not evidence of what will actually be installed.
        promotion::check_snap_identity(snap, record, architecture)?;
        // Source delivery binds the association and archive to the Snap for
        // BOTH modes: a nightly reaches users through the same channel, so an
        // unbound source bundle would ship just as visibly as an unbound stable
        // one.
        crate::source_delivery::check(
            assets
                .get(&group.association)
                .ok_or("missing source association")?,
            assets.get(&group.source).ok_or("missing source archive")?,
            snap,
        )?;
        if nightly {
            continue;
        }
        // A stable release additionally must carry sources that correspond to
        // the repository state being released.
        crate::stable_source::check(
            source_root,
            record,
            assets.get(&group.source).ok_or("missing source archive")?,
        )?;
    }
    // The checkout must be the exact immutable source being published.
    let head = crate::release_policy::git(source_root, &["rev-parse", "HEAD"])?;
    if head.trim() != record["source_sha"].as_str().unwrap_or_default() {
        return Err("publication checkout is not the checked immutable source".into());
    }
    Ok(())
}
