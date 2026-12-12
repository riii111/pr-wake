use serde::Deserialize;
use serde_json::{Map, Value};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Origin {
    thread_id: String,
    delegated: bool,
}

pub(super) fn guarded_call(
    tool: &str,
    arguments: &Map<String, Value>,
    origin: &dyn Fn(&str) -> Result<Vec<u8>, String>,
    call: impl FnOnce() -> Map<String, Value>,
) -> Result<Map<String, Value>, &'static str> {
    if tool != "send_message_to_thread" || arguments.get("hostId").is_some() {
        return Ok(call());
    }
    let worker = arguments
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or("");
    // A missing or unreadable origin cannot establish that a legacy link is safe to send to.
    let response = origin(worker).map_err(|_| "origin lookup failed")?;
    let found: Origin = serde_json::from_slice(&response).map_err(|_| "invalid origin response")?;
    if found.thread_id != worker || worker.is_empty() {
        return Err("origin thread mismatch");
    }
    if found.delegated {
        return Err("autonomous worker");
    }
    Ok(call())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::guarded_call;

    fn check(
        tool: &str,
        args: &serde_json::Value,
        origin: &dyn Fn(&str) -> Result<Vec<u8>, String>,
    ) -> Result<(), &'static str> {
        guarded_call(tool, args.as_object().expect("arguments"), origin, || {
            serde_json::Map::new()
        })
        .map(|_| ())
    }

    #[test]
    fn only_a_matching_non_delegated_origin_allows_delivery() {
        for (response, expected) in [
            (r#"{"threadId":"worker","delegated":false}"#, Ok(())),
            (
                r#"{"threadId":"worker","delegated":true}"#,
                Err("autonomous worker"),
            ),
            (
                r#"{"threadId":"other","delegated":false}"#,
                Err("origin thread mismatch"),
            ),
            (r#"{"threadId":"worker"}"#, Err("invalid origin response")),
            ("bad json", Err("invalid origin response")),
        ] {
            assert_eq!(
                check(
                    "send_message_to_thread",
                    &json!({"threadId": "worker"}),
                    &|_| Ok(response.as_bytes().to_vec())
                ),
                expected
            );
        }
        assert_eq!(
            check(
                "send_message_to_thread",
                &json!({"threadId": "worker"}),
                &|_| Err("unavailable".into())
            ),
            Err("origin lookup failed")
        );
    }

    #[test]
    fn reads_and_cloud_deliveries_do_not_query_local_origins() {
        let unavailable = |_: &str| Err("unavailable".into());
        let local = json!({"threadId": "worker"});
        let cloud = json!({"threadId": "worker", "hostId": "durable"});
        assert_eq!(check("read_thread", &local, &unavailable), Ok(()));
        assert_eq!(
            check("send_message_to_thread", &cloud, &unavailable),
            Ok(())
        );
    }
}
