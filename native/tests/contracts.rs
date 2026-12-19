use infra_services::*;
use serde_json::json;

#[test]
fn mcp_lists_and_auth() {
    let list = json!({"result":{"structuredContent":{"result":[1]},"content":[{"text":"[1]"}]}});
    assert_eq!(decode(list).unwrap(), json!([1]));
    assert!(decode(json!({"error":{"code":-32001}})).unwrap_err().auth());
    assert!(!decode(
        json!({"result":{"isError":true,"content":[{"text":"{\"code\":\"invalid_state\"}"}]}})
    )
    .unwrap_err()
    .auth());
}

#[test]
fn review_fails_closed() {
    assert!(review(json!({"decision":"approve","comments":[]}), 100, 4000).is_ok());
    for bad in [
        json!({"decision":"approve","comments":[],"extra":0}),
        json!({"decision":"request_changes","comments":[]}),
        json!({"decision":"approve","comments":[{"file":"a","line":0,"issue":"x"}]}),
    ] {
        assert!(review(bad, 100, 4000).is_err());
    }
}
