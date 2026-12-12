//! `release-tag.yml` creates tags with the repository token and starts the
//! draft workflow on them. The decision logic is tested in `release_tag.rs`;
//! these tests pin what the workflow lets that token do: which events start it,
//! which job holds which scope, that the write job checks out and builds
//! nothing, and that no outside action is unpinned and no secret is read.

use among_tools::{deb_workflow, Result};
use serde_json::{json, Value};
use std::{fs, path::Path};

fn workflow() -> Result<Value> {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.github/workflows/release-tag.yml");
    deb_workflow::read(&fs::read_to_string(path)?)
}

fn script(job: &Value) -> Result<String> {
    Ok(job["steps"]
        .as_array()
        .ok_or("steps")?
        .iter()
        .filter_map(|step| step["run"].as_str())
        .flat_map(str::lines)
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n"))
}

#[test]
fn only_a_push_to_main_or_a_manual_run_starts_it() -> Result<()> {
    let document = workflow()?;
    assert_eq!(document["on"]["push"], json!({"branches":["main"]}));
    let inputs = &document["on"]["workflow_dispatch"]["inputs"];
    assert_eq!(inputs.as_object().map(|map| map.len()), Some(3));
    assert_eq!(inputs["candidate"]["type"], "string");
    assert_eq!(inputs["candidate"]["required"], false);
    assert_eq!(inputs["stable"]["type"], "boolean");
    assert_eq!(inputs["stable"]["required"], false);
    // A stable tag must never be made by a default-valued run.
    assert_eq!(inputs["stable"]["default"], false);
    assert_eq!(inputs["release_commit"]["type"], "string");
    assert_eq!(inputs["release_commit"]["required"], false);
    assert_eq!(document["on"].as_object().map(|map| map.len()), Some(2));
    assert_eq!(document["permissions"], json!({}));
    // One group for every run, served in order, so a stable run sees a
    // candidate written before it; the long queue keeps GitHub from cancelling
    // an older pending run, which would leave a release step undone.
    assert_eq!(document["concurrency"]["group"], "release-tag");
    assert_eq!(document["concurrency"]["queue"], "max");
    assert_eq!(document["concurrency"]["cancel-in-progress"], false);
    Ok(())
}

#[test]
fn the_decision_job_can_only_read_and_the_write_job_runs_no_checked_out_code() -> Result<()> {
    let document = workflow()?;
    let jobs = document["jobs"].as_object().ok_or("jobs")?;
    assert_eq!(jobs.len(), 2);

    let decide = &jobs["decide"];
    assert_eq!(decide["permissions"], json!({"contents":"read"}));
    let steps = decide["steps"].as_array().ok_or("steps")?;
    // The branch guard is the first step: nothing is checked out or built
    // before a manual run on a ref other than main is refused.
    let guard = steps[0]["run"].as_str().ok_or("guard step")?;
    assert!(guard.contains("[ \"$GITHUB_REF\" = refs/heads/main ] ||"));
    assert!(guard.contains("exit 1"));
    assert!(steps[0].get("uses").is_none());
    let checkout = &steps[1];
    assert!(checkout["uses"]
        .as_str()
        .is_some_and(|uses| uses.starts_with("actions/checkout@")));
    assert_eq!(checkout["with"]["fetch-depth"], 0);
    assert_eq!(checkout["with"]["persist-credentials"], false);
    let shell = script(decide)?;
    assert!(shell.contains("release-tag . push \"$GITHUB_SHA\""));
    for required in [
        "release-tag . candidate \"$CANDIDATE\" \"$RELEASE_COMMIT\"",
        "release-tag . stable \"$RELEASE_COMMIT\"",
        "[ \"$GITHUB_REF\" = refs/heads/main ]",
        "give either candidate or stable, not both",
        "give candidate=N or stable=true",
    ] {
        assert!(shell.contains(required), "missing: {required}");
    }
    // The inputs reach the shell only through the environment.
    assert!(!shell.contains("${{"), "an expression is interpolated");
    // The guard is not repeated after the build, where it would be too late.
    let decision_step = &steps[3];
    assert_eq!(decision_step["id"], "decision");
    assert!(!decision_step["run"]
        .as_str()
        .ok_or("run")?
        .contains("refs/heads/main"));
    let env = &decision_step["env"];
    assert_eq!(env["CANDIDATE"], "${{ inputs.candidate }}");
    assert_eq!(env["STABLE"], "${{ inputs.stable }}");
    assert_eq!(env["RELEASE_COMMIT"], "${{ inputs.release_commit }}");

    let tag = &jobs["tag"];
    assert_eq!(
        tag["permissions"],
        json!({"contents":"write","actions":"write"})
    );
    assert_eq!(tag["needs"], "decide");
    assert_eq!(
        tag["if"],
        "needs.decide.outputs.action == 'create' || needs.decide.outputs.action == 'exists'"
    );
    for step in tag["steps"].as_array().ok_or("steps")? {
        assert!(step.get("uses").is_none(), "the write job runs an action");
    }
    for (name, job) in jobs {
        for step in job["steps"].as_array().ok_or("steps")? {
            if let Some(uses) = step["uses"].as_str() {
                let (_, revision) = uses.split_once('@').ok_or("unpinned action")?;
                assert_eq!(revision.len(), 40, "{name}: {uses}");
            }
        }
        let text = job.to_string();
        assert!(!text.contains("secrets."), "{name} reads a secret");
    }
    Ok(())
}

#[test]
fn draft_dispatch_matches_both_tag_and_commit() -> Result<()> {
    let shell = script(&workflow()?["jobs"]["tag"])?;
    // Exercise the actual dispatch decision without GitHub credentials or a
    // real tag. Missing filters leave the corresponding fixture field unbound.
    let github = r#"
        gh() {
            case "$1 $2" in
                "api repos/$GITHUB_REPOSITORY/compare/main...$SHA") echo identical ;;
                "run list")
                    [[ "$PREVIOUS_SHA" != unavailable ]] || return 42
                    shift 2
                    local branch="" commit=""
                    while (( $# )); do
                        case "$1" in
                            --branch) branch="$2" ;;
                            --commit) commit="$2" ;;
                            --repo|--workflow|--json|--jq) ;;
                            *) return 2 ;;
                        esac
                        shift 2
                    done
                    if [[ (-z "$branch" || "$branch" == "$PREVIOUS_TAG") &&
                          (-z "$commit" || "$commit" == "$PREVIOUS_SHA") ]]; then
                        echo 1
                    else
                        echo 0
                    fi ;;
                "workflow run")
                    [[ "$*" == "workflow run release-draft.yml --repo $GITHUB_REPOSITORY --ref $TAG" ]] || return 3
                    echo dispatched ;;
                *) return 4 ;;
            esac
        }
    "#;
    let sha = "a".repeat(40);
    let old = "b".repeat(40);
    for (tag, previous, status, dispatches) in [
        ("v1.0.0", old.as_str(), 0, 1),
        ("v1.0.0", sha.as_str(), 0, 0),
        ("v1.0.0-rc.1", sha.as_str(), 0, 1),
        ("v1.0.0", "unavailable", 42, 0),
    ] {
        let output = std::process::Command::new("/bin/bash")
            .env_clear()
            .env("PATH", "/nonexistent")
            .env("GITHUB_REPOSITORY", "fixture/repo")
            .env("ACTION", "exists")
            .env("TAG", "v1.0.0")
            .env("SHA", &sha)
            .env("PREVIOUS_TAG", tag)
            .env("PREVIOUS_SHA", previous)
            .args(["-c", &format!("{github}\n{shell}")])
            .output()?;
        assert_eq!(output.status.code(), Some(status), "{output:?}");
        let stdout = String::from_utf8(output.stdout)?;
        assert_eq!(
            stdout.lines().filter(|line| *line == "dispatched").count(),
            dispatches,
            "{tag} at {previous}: {stdout}"
        );
    }
    Ok(())
}

#[test]
fn the_write_job_only_creates_the_decided_tag_and_starts_the_draft() -> Result<()> {
    let document = workflow()?;
    let tag = &document["jobs"]["tag"];
    assert_eq!(tag["env"]["ACTION"], "${{ needs.decide.outputs.action }}");
    assert_eq!(tag["env"]["TAG"], "${{ needs.decide.outputs.tag }}");
    assert_eq!(tag["env"]["SHA"], "${{ needs.decide.outputs.sha }}");
    let shell = script(tag)?;
    // Outputs reach the shell only through the environment, and are validated.
    assert!(
        !shell.contains("${{"),
        "an expression is interpolated into the script"
    );
    for required in [
        "^v[0-9]+\\.[0-9]+\\.[0-9]+(-rc\\.[0-9]+)?$",
        "^[0-9a-f]{40}$",
        // The write job re-checks that the commit is main or its ancestor.
        "compare/main...$SHA\" --jq .status",
        "identical|behind) ;;",
        "is not contained in main",
        "if [ \"$ACTION\" = create ]; then",
        "git/refs\" -f \"ref=refs/tags/$TAG\" -f \"sha=$SHA\"",
        // A rerun of failed jobs finds the tag already made: same commit is
        // accepted, another commit is an error.
        "git/matching-refs/tags/$TAG\"",
        "select(.ref == \\\"refs/tags/$TAG\\\")",
        "elif [ \"$current\" = \"$SHA\" ]; then",
        "gh workflow run release-draft.yml --repo \"$repo\" --ref \"$TAG\"",
    ] {
        assert!(shell.contains(required), "missing: {required}");
    }
    let compare = shell.find("compare/main...$SHA").ok_or("no compare")?;
    let create = shell.find("git/refs\" -f").ok_or("no ref creation")?;
    assert!(
        compare < create,
        "the ancestry check must precede the tag creation"
    );
    for forbidden in [
        "gh release",
        "draft=false",
        "--method DELETE",
        "--method PATCH",
        "--force",
    ] {
        assert!(!shell.contains(forbidden), "{forbidden}");
    }
    Ok(())
}
