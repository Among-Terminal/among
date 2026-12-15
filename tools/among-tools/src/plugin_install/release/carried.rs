//! A carried package is bound to the release that actually holds its bytes.
use super::{metadata, number, observation, resolve, text, REPOSITORY};
use crate::Result;
use serde_json::{json, Value};
use std::{collections::BTreeMap, path::Path};

pub(super) fn references(
    snapshot: &Value,
    selections: &[(&Value, &Value)],
) -> Result<BTreeMap<u64, String>> {
    let mut releases = BTreeMap::new();
    let mut own = false;
    for (version, _) in selections {
        let Some(reference) = version.get("release") else {
            own = true;
            continue;
        };
        let id = number(reference, "id")?;
        let tag = text(reference, "tag")?;
        if id == 0
            || !observation::tag_name(tag)
            || reference != &json!({"id":id,"tag":tag})
            || snapshot["prerelease"] == true
            || snapshot["id"] == id
            || snapshot["tag"] == tag
            || releases
                .iter()
                .any(|(key, value)| (*key == id) != (value == tag))
        {
            return Err("invalid or conflicting carried release reference".into());
        }
        releases.insert(id, tag.to_owned());
        if releases.len() > 8 {
            return Err("too many carried releases".into());
        }
        for package in version["artifacts"].as_array().ok_or("artifacts absent")? {
            if observation::asset(snapshot, text(package, "asset")?).is_ok() {
                return Err("carried package is also present in the current release".into());
            }
        }
    }
    if !own {
        return Err("catalogue has no package of its own".into());
    }
    Ok(releases)
}

pub(super) fn facts(snapshot: &Value, binding: &Value, chain: &Value) -> Result<Value> {
    let catalogue = observation::asset(snapshot, "among-plugins.json")?;
    let revision = text(binding, "commit")?;
    let name = format!("source-{revision}.tar.gz");
    let source = observation::asset(snapshot, &name)?;
    if !(1..=1024 * 1024).contains(&number(catalogue, "size")?)
        || !(1..=32 * 1024 * 1024).contains(&number(source, "size")?)
    {
        return Err("catalogue or source archive size outside release limits".into());
    }
    let facts = json!({"catalogue_revision":revision, "catalogue_sha256":catalogue["sha256"],
        "catalogue_size":catalogue["size"], "source_revision":revision,"release_id":snapshot["id"],
        "release_snapshot":snapshot,"release_binding":binding,"tag_chain":chain,
        "source_archive":name,"source_asset_id":source["id"],"source_size":source["size"],
        "source_sha256":source["sha256"]});
    observation::validate_chain(&facts)?;
    Ok(facts)
}

pub(super) fn observe(
    root: &Path,
    references: &BTreeMap<u64, String>,
    pass: &str,
) -> Result<Vec<Value>> {
    references
        .iter()
        .map(|(id, tag)| {
            let prefix = format!("{pass}-carried-{id}");
            let snapshot = observation::snapshot(&metadata(
                root,
                &format!("repositories/{REPOSITORY}/releases/{id}"),
                &format!("{prefix}.json"),
            )?)?;
            if snapshot["id"] != *id || snapshot["tag"] != *tag {
                return Err("carried release identity differs from its reference".into());
            }
            let (binding, chain) = resolve(root, &snapshot, &prefix)?;
            facts(&snapshot, &binding, &chain)
        })
        .collect()
}

pub(super) fn validate(inputs: &Value, selections: &[(&Value, &Value)]) -> Result<()> {
    let references = references(&inputs["release_snapshot"], selections)?;
    let Some(records) = inputs.get("carried") else {
        if references.is_empty() {
            return Ok(());
        }
        return Err("missing carried release observations".into());
    };
    let records = records.as_array().ok_or("invalid carried observations")?;
    if references.is_empty()
        || records.len() != references.len()
        || inputs["candidate"] == true
        || inputs.get("published_pin").is_some()
    {
        return Err("unexpected carried release observations".into());
    }
    for ((id, tag), record) in references.iter().zip(records) {
        let snapshot = &record["release_snapshot"];
        observation::validate_snapshot(snapshot)?;
        if snapshot["prerelease"] == true
            || snapshot["id"] != *id
            || snapshot["tag"] != *tag
            || facts(snapshot, &record["release_binding"], &record["tag_chain"])? != *record
        {
            return Err("inconsistent carried release evidence".into());
        }
    }
    Ok(())
}

pub fn holder<'a>(inputs: &'a Value, version: &Value) -> Result<&'a Value> {
    let Some(reference) = version.get("release") else {
        return Ok(inputs);
    };
    inputs["carried"]
        .as_array()
        .and_then(|records| {
            records.iter().find(|r| {
                r["release_id"] == reference["id"]
                    && r["release_snapshot"]["tag"] == reference["tag"]
            })
        })
        .ok_or_else(|| "missing matching carried release observation".into())
}
