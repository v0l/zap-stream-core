use anyhow::Result;
use serde::Serialize;
use zap_stream_core::forward_target::{ForwardTarget, redact_target};
use zap_stream_db::{UserStreamForward, ZapStreamDb};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ForwardFinding {
    pub id: u64,
    pub user_id: u64,
    pub reason: String,
    pub target: String,
}

pub fn audit_forwards(forwards: &[UserStreamForward]) -> Vec<ForwardFinding> {
    forwards
        .iter()
        .filter_map(|f| {
            ForwardTarget::parse(&f.target)
                .err()
                .map(|e| ForwardFinding {
                    id: f.id,
                    user_id: f.user_id,
                    reason: e.reason().to_string(),
                    target: redact_target(&f.target),
                })
        })
        .collect()
}

pub async fn audit_database(db: &ZapStreamDb) -> Result<Vec<ForwardFinding>> {
    Ok(audit_forwards(&db.get_all_forwards().await?))
}

pub fn render(findings: &[ForwardFinding], json: bool) -> String {
    if json {
        return serde_json::to_string(findings).unwrap_or_default();
    }
    let mut out = String::new();
    for f in findings {
        out.push_str(&format!(
            "forward {} user {} {} {}\n",
            f.id, f.user_id, f.reason, f.target
        ));
    }
    out.push_str(&format!("{} invalid forward(s)\n", findings.len()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fwd(id: u64, target: &str) -> UserStreamForward {
        UserStreamForward {
            id,
            user_id: 7,
            name: "n".into(),
            target: target.into(),
            disabled: false,
            external_id: None,
        }
    }

    #[test]
    fn lists_only_failing_targets_with_redacted_keys() {
        let rows = vec![
            fwd(1, "rtmp://a.rtmp.youtube.com/live2/goodkey"),
            fwd(2, "rtmp://127.0.0.1/live/secretkey"),
            fwd(3, "file:///etc/passwd"),
            fwd(4, ""),
        ];
        let found = audit_forwards(&rows);
        let ids: Vec<u64> = found.iter().map(|f| f.id).collect();
        assert_eq!(ids, vec![2, 3, 4]);
        assert_eq!(found[0].reason, "forbidden_address");
        assert_eq!(found[1].reason, "scheme_not_allowed");
        assert_eq!(found[2].reason, "empty");
        let text = render(&found, false);
        assert!(!text.contains("secretkey"));
        assert!(text.contains("3 invalid forward(s)"));
        assert!(render(&found, true).contains("\"id\":2"));
    }

    #[test]
    fn clean_table_has_no_findings() {
        let found = audit_forwards(&[fwd(1, "rtmps://live.twitch.tv:443/app/key")]);
        assert!(found.is_empty());
        assert_eq!(render(&found, false), "0 invalid forward(s)\n");
    }
}
