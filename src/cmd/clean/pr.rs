use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

use serde::Serialize;

const PR_QUERY_CHUNK: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PrState {
    Open,
    Merged,
    Closed,
}

impl PrState {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.to_ascii_uppercase().as_str() {
            "OPEN" => Some(Self::Open),
            "MERGED" => Some(Self::Merged),
            "CLOSED" => Some(Self::Closed),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Merged => "merged",
            Self::Closed => "closed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PrInfo {
    pub state: PrState,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merged_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub number: Option<u64>,
}

impl PrInfo {
    pub fn state_label(&self) -> &'static str {
        self.state.label()
    }
}

pub type PrMap = HashMap<String, PrInfo>;

/// Look up the newest GitHub pull request for each given branch using `gh`.
/// Returns `None` when `origin` is not on GitHub or `gh` is unavailable.
pub fn lookup_prs(root: &Path, branches: &[String]) -> Option<PrMap> {
    if branches.is_empty() || !github_origin(root) {
        return None;
    }
    gh_pr_map_for(root, branches).or_else(|| gh_pr_map(root))
}

fn github_origin(dir: &Path) -> bool {
    crate::git::git_output_in(dir, &["remote", "get-url", "origin"])
        .map(|url| url.contains("github.com"))
        .unwrap_or(false)
}

fn gh_pr_map_for(dir: &Path, branches: &[String]) -> Option<PrMap> {
    let chunks: Vec<Option<PrMap>> = std::thread::scope(|s| {
        let handles: Vec<_> = branches
            .chunks(PR_QUERY_CHUNK)
            .map(|chunk| s.spawn(move || gh_pr_chunk(dir, chunk)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().ok().flatten())
            .collect()
    });
    let mut map = HashMap::new();
    for chunk in chunks {
        map.extend(chunk?);
    }
    Some(map)
}

fn gh_pr_chunk(dir: &Path, branches: &[String]) -> Option<PrMap> {
    let output = Command::new("gh")
        .args([
            "api",
            "graphql",
            "-F",
            "owner={owner}",
            "-F",
            "name={repo}",
            "-f",
            &format!("query={}", pr_query(branches)),
        ])
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_pr_response(&serde_json::from_slice(&output.stdout).ok()?, branches)
}

fn pr_query(branches: &[String]) -> String {
    let fields: String = branches
        .iter()
        .enumerate()
        .map(|(i, branch)| {
            format!(
                "b{i}: pullRequests(headRefName: {}, first: 1, orderBy: {{field: CREATED_AT, direction: DESC}}) {{ nodes {{ number state title mergedAt headRefOid }} }}\n",
                serde_json::Value::from(branch.as_str())
            )
        })
        .collect();
    format!(
        "query($owner: String!, $name: String!) {{ repository(owner: $owner, name: $name) {{\n{fields}}} }}"
    )
}

fn parse_pr_response(value: &serde_json::Value, branches: &[String]) -> Option<PrMap> {
    let repository = value.get("data")?.get("repository")?;
    let mut map = HashMap::new();
    for (i, branch) in branches.iter().enumerate() {
        let Some(node) = repository
            .get(format!("b{i}"))
            .and_then(|prs| prs.get("nodes"))
            .and_then(|nodes| nodes.get(0))
        else {
            continue;
        };
        if let Some(pr) = pr_info(node) {
            map.insert(branch.clone(), pr);
        }
    }
    Some(map)
}

fn pr_info(item: &serde_json::Value) -> Option<PrInfo> {
    Some(PrInfo {
        state: PrState::parse(item.get("state")?.as_str()?)?,
        title: item.get("title")?.as_str()?.to_string(),
        merged_at: item
            .get("mergedAt")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        head_sha: item
            .get("headRefOid")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        number: item.get("number").and_then(|v| v.as_u64()),
    })
}

fn gh_pr_map(dir: &Path) -> Option<PrMap> {
    let output = Command::new("gh")
        .args([
            "pr",
            "list",
            "--state",
            "all",
            "--json",
            "headRefName,state,title,mergedAt,headRefOid,number",
            "--limit",
            "1000",
        ])
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_pr_list(&serde_json::from_slice(&output.stdout).ok()?)
}

fn parse_pr_list(value: &serde_json::Value) -> Option<PrMap> {
    let mut map = HashMap::new();
    for item in value.as_array()? {
        let branch = item.get("headRefName")?.as_str()?.to_string();
        if let Some(pr) = pr_info(item) {
            map.entry(branch).or_insert(pr);
        }
    }
    Some(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pr_query_asks_only_for_given_branches() {
        let branches = vec!["feat/x".to_string(), "we\"ird".to_string()];
        let query = pr_query(&branches);
        assert!(query.contains(r#"b0: pullRequests(headRefName: "feat/x""#));
        assert!(query.contains(r#"b1: pullRequests(headRefName: "we\"ird""#));
        assert!(query.contains("first: 1"));
        assert!(query.contains("direction: DESC"));
        assert!(!query.contains("b2:"));
    }

    #[test]
    fn pr_response_maps_aliases_and_skips_unknown_states() {
        let branches = vec![
            "feat/odd".to_string(),
            "feat/merged".to_string(),
            "feat/none".to_string(),
        ];
        let response = serde_json::json!({"data": {"repository": {
            "b0": {"nodes": [{"state": "DRAFT", "title": "t", "mergedAt": null, "headRefOid": "aaa", "number": 1}]},
            "b1": {"nodes": [{"state": "MERGED", "title": "ship", "mergedAt": "2026-09-18T12:34:37Z", "headRefOid": "bbb", "number": 7}]},
            "b2": {"nodes": []},
        }}});
        let map = parse_pr_response(&response, &branches).unwrap();
        assert_eq!(map.len(), 1);
        let pr = &map["feat/merged"];
        assert_eq!(pr.state, PrState::Merged);
        assert_eq!(pr.head_sha.as_deref(), Some("bbb"));
        assert_eq!(pr.number, Some(7));
    }

    #[test]
    fn pr_list_prefers_newest_entry() {
        let listed = serde_json::json!([
            {"headRefName": "feat/x", "state": "OPEN", "title": "second", "mergedAt": null, "headRefOid": "bbb", "number": 2},
            {"headRefName": "feat/x", "state": "CLOSED", "title": "first", "mergedAt": null, "headRefOid": "aaa", "number": 1},
        ]);
        let map = parse_pr_list(&listed).unwrap();
        assert_eq!(map["feat/x"].state, PrState::Open);
        assert_eq!(map["feat/x"].head_sha.as_deref(), Some("bbb"));
    }
}
