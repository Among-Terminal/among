use super::*;
use crate::plugin_install::release::{self, fixture::Fixture};
use std::fs;

#[test]
fn current_schema2_observation_reopens_real_files_without_historical_pins() -> Result<()> {
    let fixture = Fixture::new()?;
    assert_eq!(release::verify(&fixture.root)?, fixture.inputs);
    assert_eq!(release::profile_inputs(&fixture.root)?, fixture.inputs);
    assert_eq!(
        release::catalogue(&fixture.root, &fixture.inputs)?,
        fixture.catalogue
    );
    Ok(())
}

#[test]
fn corrupt_release_package_catalogue_and_tag_facts_refuse_without_rewriting_files() -> Result<()> {
    for field in [
        "schema",
        "publisher",
        "release",
        "catalogue",
        "revision",
        "asset",
        "binding",
        "cycle",
        "snapshot",
        "source",
    ] {
        let mut fixture = Fixture::new()?;
        let catalogue_before = fs::read(fixture.root.join("among-plugins.json"))?;
        match field {
            "schema" => fixture.inputs["schema_version"] = json!(1),
            "publisher" => fixture.inputs["publisher_id"] = json!(PUBLISHER + 1),
            "release" => fixture.inputs["release_id"] = json!(901),
            "catalogue" => fixture.inputs["catalogue_sha256"] = json!("b".repeat(64)),
            "revision" => fixture.inputs["source_revision"] = json!("c".repeat(40)),
            "asset" => fixture.inputs["plugins"][0]["asset_id"] = json!(999),
            "binding" => fixture.inputs["release_binding"]["object"] = json!("d".repeat(40)),
            "cycle" => {
                fixture.inputs["tag_chain"] =
                    json!([["tag", "a".repeat(40)], ["commit", "a".repeat(40)]])
            }
            "snapshot" => {
                fixture.inputs["release_snapshot"]["assets"]
                    .as_array_mut()
                    .ok_or("fixture assets absent")?
                    .pop();
            }
            _ => fixture.inputs["source_sha256"] = json!("e".repeat(64)),
        }
        fixture.save()?;
        let before = fs::read(fixture.root.join("inputs.json"))?;
        assert!(release::verify(&fixture.root).is_err(), "{field}");
        assert!(release::profile_inputs(&fixture.root).is_err(), "{field}");
        assert_eq!(fs::read(fixture.root.join("inputs.json"))?, before);
        assert_eq!(
            fs::read(fixture.root.join("among-plugins.json"))?,
            catalogue_before
        );
    }
    Ok(())
}

#[test]
fn catalogue_refuses_schema1_embedded_ids_and_missing_other_architecture_bindings() -> Result<()> {
    let fixture = Fixture::new()?;
    let architecture = text(&fixture.inputs, "architecture")?;
    for mutation in [
        "schema",
        "release_id",
        "asset_id",
        "other_arch_digest",
        "member",
    ] {
        let mut catalogue = fixture.catalogue.clone();
        let version = &mut catalogue["plugins"][0]["versions"][0];
        match mutation {
            "schema" => catalogue["schema_version"] = json!(1),
            "release_id" => version["release_id"] = json!(900),
            "asset_id" => version["artifacts"][0]["asset_id"] = json!(100),
            "other_arch_digest" => version["artifacts"][1]["sha256"] = json!("f".repeat(64)),
            _ => version["artifacts"][0]["members"][0]["sha256"] = json!("f".repeat(64)),
        }
        assert!(
            validate(&fixture.inputs, &catalogue, architecture).is_err(),
            "{mutation}"
        );
    }
    Ok(())
}

#[test]
fn carried_references_must_be_unambiguous_and_leave_an_own_package() -> Result<()> {
    let snapshot = json!({"id":900,"tag":"v0.2.0","assets":[]});
    let own = json!({});
    let carried =
        json!({"release":{"id":899,"tag":"v0.1.0"},"artifacts":[{"asset":"clock.tar.gz"}]});
    let rows = [(&own, &own), (&carried, &own), (&carried, &own)];
    let references = release::carried::references(&snapshot, &rows)?;
    assert_eq!(
        references.into_iter().collect::<Vec<_>>(),
        [(899, "v0.1.0".to_owned())]
    );
    assert!(release::carried::references(&snapshot, &rows[1..]).is_err());
    for reference in [
        json!({"id":900,"tag":"v0.1.1"}),
        json!({"id":897,"tag":"v0.2.0"}),
        json!({"id":899,"tag":"v0.1.1"}),
        json!({"id":898,"tag":"v0.1.0"}),
        json!({"id":0,"tag":"v0.1.1"}),
        json!({"id":898,"tag":"v0.1.1","other":true}),
    ] {
        let other = json!({"release":reference,"artifacts":[]});
        assert!(release::carried::references(
            &snapshot,
            &[(&own, &own), (&carried, &own), (&other, &own)]
        )
        .is_err());
    }
    let mut invalid = snapshot.clone();
    invalid["prerelease"] = json!(true);
    assert!(release::carried::references(&invalid, &rows).is_err());
    invalid = snapshot;
    invalid["assets"] = json!([{"name":"clock.tar.gz"}]);
    assert!(release::carried::references(&invalid, &rows).is_err());
    Ok(())
}

#[test]
fn mixed_stable_catalogue_reopens_the_original_package_and_source() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let revision = "b".repeat(40);
    let source = b"previous stable source";
    let name = format!("source-{revision}.tar.gz");
    let digest = storage::sha256(&source[..])?;
    let receipt = serde_json::to_vec(&json!({"repository_id":REPOSITORY,"revision":revision,
        "source_archive":name,"source_sha256":digest}))?;
    fs::write(fixture.root.join("source-899.tar.gz"), source)?;
    fs::write(fixture.root.join("clock/SOURCE.json"), &receipt)?;
    let version = &mut fixture.catalogue["plugins"][0]["versions"][0];
    version["release"] = json!({"id":899,"tag":"v0.1.0"});
    version["revision"] = json!(revision);
    for package in version["artifacts"]
        .as_array_mut()
        .ok_or("missing fixture packages")?
    {
        let member = package["members"]
            .as_array_mut()
            .ok_or("missing fixture members")?
            .iter_mut()
            .find(|m| m["path"] == "SOURCE.json")
            .ok_or("missing fixture source receipt")?;
        member["size"] = json!(receipt.len());
        member["sha256"] = json!(storage::sha256(receipt.as_slice())?);
    }
    let bytes = serde_json::to_vec(&fixture.catalogue)?;
    fs::write(fixture.root.join("among-plugins.json"), &bytes)?;
    let inputs = &mut fixture.inputs;
    let sha = storage::sha256(bytes.as_slice())?;
    inputs["catalogue_sha256"] = json!(sha);
    inputs["catalogue_size"] = json!(bytes.len());
    inputs["plugins"][0]["revision"] = json!(revision);
    inputs["plugins"][0]["release_id"] = json!(899);
    let assets = inputs["release_snapshot"]["assets"]
        .as_array_mut()
        .ok_or("missing fixture assets")?;
    let mut earlier = assets
        .iter()
        .filter(|a| a["id"] == 100 || a["id"] == 101 || a["id"] == 600)
        .cloned()
        .collect::<Vec<_>>();
    earlier.push(json!({"name":name,"id":501,"size":source.len(),"sha256":digest}));
    assets.retain(|a| a["id"] != 100 && a["id"] != 101);
    let current = assets
        .iter_mut()
        .find(|a| a["id"] == 600)
        .ok_or("missing fixture catalogue")?;
    current["size"] = json!(bytes.len());
    current["sha256"] = json!(sha);
    let owner = release::carried::facts(
        &json!({"id":899,"tag":"v0.1.0","assets":earlier}),
        &json!({"tag":"v0.1.0","object":revision,"commit":revision}),
        &json!([["commit", revision]]),
    )?;
    inputs["carried"] = json!([owner]);
    fixture.save()?;
    assert_eq!(release::verify(&fixture.root)?, fixture.inputs);
    let architecture = text(&fixture.inputs, "architecture")?;
    let output = fixture.root.join("export");
    assert!(release::published::export_catalogue(&fixture.root, &output).is_err());
    assert!(!output.exists());
    for mutation in 0..10 {
        let mut inputs = fixture.inputs.clone();
        let record = &mut inputs["carried"][0];
        match mutation {
            0 => record["release_snapshot"]["prerelease"] = json!(true),
            1 => record["release_snapshot"]["id"] = json!(901),
            2 => record["release_binding"]["tag"] = json!("v0.1.1"),
            3 => record["tag_chain"][0][1] = json!("c".repeat(40)),
            4 => record["release_snapshot"]["assets"][1]["sha256"] = json!("f".repeat(64)),
            5 => record["release_snapshot"]["assets"][2]["sha256"] = json!("f".repeat(64)),
            6 => inputs["candidate"] = json!(true),
            7 => inputs["published_pin"] = json!({}),
            8 => inputs["carried"] = json!([]),
            _ => inputs["plugins"][0]["release_id"] = json!(900),
        }
        assert!(
            validate(&inputs, &fixture.catalogue, architecture).is_err(),
            "{mutation}"
        );
    }
    fs::write(fixture.root.join("source-899.tar.gz"), b"substitution")?;
    assert!(release::verify(&fixture.root).is_err());
    Ok(())
}

#[test]
fn complete_api_inventory_refuses_missing_flags_duplicate_names_and_invalid_asset_digests(
) -> Result<()> {
    let fixture = Fixture::new()?;
    let assets = fixture.inputs["release_snapshot"]["assets"]
        .as_array()
        .ok_or("fixture assets absent")?
        .iter()
        .map(|entry| {
            Ok(
                json!({"id":entry["id"],"name":entry["name"],"size":entry["size"],
                "state":"uploaded","digest":format!("sha256:{}",text(entry, "sha256")?)}),
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let release = json!({"id":900,"tag_name":"v0.2.0","draft":false,"prerelease":false,"immutable":true,"assets":assets});
    assert_eq!(snapshot(&release)?, fixture.inputs["release_snapshot"]);
    for mutation in [
        "draft",
        "prerelease",
        "immutable",
        "missing",
        "duplicate",
        "digest",
        "overflow",
    ] {
        let mut value = release.clone();
        match mutation {
            "draft" => value["draft"] = json!(true),
            "prerelease" => value["prerelease"] = json!(true),
            "immutable" => value["immutable"] = json!(false),
            "missing" => {
                value
                    .as_object_mut()
                    .ok_or("fixture release is not an object")?
                    .remove("immutable");
            }
            "duplicate" => value["assets"][1]["name"] = value["assets"][0]["name"].clone(),
            "digest" => value["assets"][1]["digest"] = Value::Null,
            _ => {
                let entry = value["assets"][0].clone();
                value["assets"] = json!(vec![entry; 65]);
            }
        }
        assert!(snapshot(&value).is_err(), "{mutation}");
    }
    Ok(())
}

#[test]
fn selection_returns_each_plugin_for_the_requested_native_architecture_only() -> Result<()> {
    let fixture = Fixture::new()?;
    for architecture in ["amd64", "arm64"] {
        let selected = select(&fixture.catalogue, architecture)?;
        assert_eq!(selected.len(), 3);
        for (version, artifact) in selected {
            assert_eq!(version["revision"], fixture.inputs["source_revision"]);
            assert_eq!(artifact["architecture"], architecture);
            assert_eq!(
                artifact["asset"],
                format!(
                    "{}-0.2.0-linux-{architecture}.tar.gz",
                    text(&version["manifest"], "id")?
                )
            );
        }
    }
    for architecture in ["", "x86_64", "aarch64", "riscv64", "latest"] {
        assert!(
            select(&fixture.catalogue, architecture).is_err(),
            "{architecture}"
        );
    }
    Ok(())
}

#[test]
fn selection_refuses_duplicated_plugins_architectures_and_package_dependencies() -> Result<()> {
    let fixture = Fixture::new()?;
    for mutation in [
        "plugin",
        "architecture",
        "dependencies",
        "unknown",
        "versions",
    ] {
        let mut catalogue = fixture.catalogue.clone();
        match mutation {
            "plugin" => catalogue["plugins"][1] = catalogue["plugins"][0].clone(),
            "architecture" => {
                catalogue["plugins"][0]["versions"][0]["artifacts"][0]["architecture"] =
                    json!("arm64")
            }
            "dependencies" => {
                catalogue["plugins"][0]["versions"][0]["artifacts"][1]["dependencies"] =
                    json!(["compile-locally"])
            }
            "unknown" => catalogue["plugins"][0]["id"] = json!("other"),
            _ => {
                let version = catalogue["plugins"][0]["versions"][0].clone();
                catalogue["plugins"][0]["versions"] = json!([version.clone(), version]);
            }
        }
        assert!(select(&catalogue, "amd64").is_err(), "{mutation}");
    }
    Ok(())
}
