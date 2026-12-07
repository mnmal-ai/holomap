//! The binary's per-line contract: every request line gets exactly one JSON
//! response line, and a bad request never takes down the ones behind it.

use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn every_request_line_gets_one_json_response_line() {
    let params = |n_components: u64, min_cluster_size: u64| {
        format!(
            r#""params":{{"n_components":{n_components},"n_neighbors":2,"min_cluster_size":{min_cluster_size},"seed":1}}"#
        )
    };
    let six = "[[1,0],[0,1],[1,1],[2,1],[1,3],[0.5,1]]";
    let requests = [
        // fewer rows than min_cluster_size: hdbscan would panic
        format!(
            r#"{{"protocol_version":1,"vectors":[[1,0],[0,1]],{}}}"#,
            params(0, 5)
        ),
        // min_cluster_size below 2: hdbscan would print a warning to stdout
        format!(
            r#"{{"protocol_version":1,"vectors":{six},{}}}"#,
            params(0, 1)
        ),
        // oversized n_components: holomap would abort on allocation
        format!(
            r#"{{"protocol_version":1,"vectors":{six},{}}}"#,
            params(4294967295, 2)
        ),
        "not json".to_string(),
        format!(
            r#"{{"protocol_version":1,"vectors":{six},{}}}"#,
            params(0, 2)
        ),
    ];

    let mut child = Command::new(env!("CARGO_BIN_EXE_holomap-clusterer"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn");
    let mut stdin = child.stdin.take().expect("stdin");
    for request in &requests {
        writeln!(stdin, "{request}").expect("write");
    }
    drop(stdin);
    let output = child.wait_with_output().expect("wait");
    assert!(output.status.success(), "exit {:?}", output.status);

    let stdout = String::from_utf8(output.stdout).expect("utf8");
    let responses: Vec<serde_json::Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}")))
        .collect();
    assert_eq!(responses.len(), requests.len(), "{stdout}");
    let failed: Vec<bool> = responses.iter().map(|r| r.get("error").is_some()).collect();
    assert_eq!(failed, [true, false, true, true, false], "{stdout}");
}
