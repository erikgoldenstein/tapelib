//! Who may call what (Inv. 10: agents and verifiers can only add; reads need any role; the
//! rest is admin).
//!
//! Decisions are made on the **route template** axum matched (`/v1/ingests/{id}/seal`), never
//! on path prefixes, and every write route is listed here explicitly: a new write route is
//! admin-only until it is added, and `tests` check that this table and the OpenAPI document
//! name the same routes.

use axum::http::Method;
use tapelib_api::Role;

use Role::{Agent, Analyzer, Verifier, Worker};

/// Exact routes permitted for least-privilege `Role::Analyzer` workers.
/// Checked STRICTLY BEFORE the blanket `GET | HEAD` rule so external analyzers can NEVER
/// read arbitrary originals, catalog dumps, SSE streams, or other jobs' inputs.
pub const ANALYZER_ROUTES: &[(&str, &str)] = &[
    ("POST", "/v1/jobs/analyze/claim"),
    ("POST", "/v1/jobs/analyze/{id}/heartbeat"),
    ("GET", "/v1/jobs/analyze/{id}/input/{idx}"),
    ("HEAD", "/v1/jobs/analyze/{id}/input/{idx}"),
    ("PUT", "/v1/jobs/analyze/{id}/result"),
    ("POST", "/v1/jobs/analyze/{id}/complete"),
    ("POST", "/v1/jobs/analyze/{id}/fail"),
];

/// Write routes (anything but GET) that roles other than admin may call. Admin may call every
/// route; every non-`Analyzer` role may call every GET route.
pub const WRITES: &[(&str, &str, &[Role])] = &[
    ("POST", "/v1/analyses", &[]),
    ("POST", "/v1/cards/infer", &[Role::Reader, Agent]),
    ("POST", "/v1/checkout", &[Role::Reader, Agent]),
    ("POST", "/v1/clips/search/visual", &[Role::Reader, Agent]),
    ("POST", "/v1/clock-periods", &[]),
    ("DELETE", "/v1/contents/{cid}", &[]),
    ("POST", "/v1/contents/{cid}/analyze", &[]),
    ("POST", "/v1/contents/{cid}/markers", &[Agent]),
    ("DELETE", "/v1/contents/{cid}/markers/{marker_id}", &[]),
    ("PUT", "/v1/contents/{cid}", &[Agent]),
    ("POST", "/v1/derived/{cid}/{recipe}", &[Worker]),
    ("PUT", "/v1/derived/{cid}/{recipe}", &[Worker]),
    // Reachable without a client certificate when online enrollment is on (see `PUBLIC`).
    ("POST", "/v1/enroll/redeem", &[]),
    ("POST", "/v1/enroll/tokens", &[]),
    ("POST", "/v1/fixity/run", &[]),
    ("POST", "/v1/have", &[Agent, Verifier]),
    ("POST", "/v1/health-reports", &[Worker]),
    ("POST", "/v1/ingests", &[Agent]),
    ("POST", "/v1/ingests/{id}/fail", &[Agent]),
    ("POST", "/v1/ingests/{id}/offer", &[Agent]),
    // "Format anyway" at the device the card is in; journaled with the caller's name.
    ("POST", "/v1/ingests/{id}/override", &[Agent]),
    ("POST", "/v1/ingests/{id}/scanned", &[Agent]),
    ("POST", "/v1/ingests/{id}/seal", &[Agent]),
    ("POST", "/v1/ingests/{id}/staged", &[Agent]),
    ("POST", "/v1/ingests/{id}/verify", &[Agent]),
    ("POST", "/v1/jobs/analyze/claim", &[Worker, Analyzer]),
    (
        "POST",
        "/v1/jobs/analyze/{id}/complete",
        &[Worker, Analyzer],
    ),
    ("POST", "/v1/jobs/analyze/{id}/fail", &[Worker, Analyzer]),
    (
        "POST",
        "/v1/jobs/analyze/{id}/heartbeat",
        &[Worker, Analyzer],
    ),
    ("PUT", "/v1/jobs/analyze/{id}/result", &[Worker, Analyzer]),
    ("POST", "/v1/lut-rules", &[]),
    ("DELETE", "/v1/lut-rules/{id}", &[]),
    ("POST", "/v1/luts", &[]),
    ("DELETE", "/v1/luts/{id}", &[]),
    ("POST", "/v1/projects", &[Agent]),
    ("POST", "/v1/proposals/{id}/accept", &[]),
    ("POST", "/v1/proposals/{id}/reject", &[]),
    // Agents only for their own locations (checked in the handler).
    ("POST", "/v1/reclaim", &[Agent]),
    ("POST", "/v1/renders/{id}", &[Worker]),
    ("PUT", "/v1/renders/{id}", &[Worker]),
    ("POST", "/v1/renders/{id}/fail", &[Worker]),
    ("POST", "/v1/selects", &[Agent]),
    ("PUT", "/v1/selects/{id}", &[Agent]),
    ("DELETE", "/v1/selects/{id}", &[]),
    ("POST", "/v1/selects/{id}/render", &[Agent]),
    ("POST", "/v1/shoot-decisions", &[]),
    // Agents may add tags; removing them is admin-only (checked in the handler: Inv. 10).
    ("POST", "/v1/tags", &[Agent]),
    // Agents and verifiers only for their own locations (checked in the handler).
    ("POST", "/v1/verifications", &[Agent, Verifier]),
    ("POST", "/v1/views", &[]),
];

/// Routes reachable without a client certificate when online enrollment is configured
/// (protected by CA fingerprint pinning and a single-use token).
pub const PUBLIC: &[(&str, &str)] = &[("GET", "/v1/enroll/ca"), ("POST", "/v1/enroll/redeem")];

/// Whether `role` may call `method` on the route `template`.
#[must_use]
pub fn allowed(role: Role, method: &Method, template: &str) -> bool {
    if role == Role::Analyzer {
        return ANALYZER_ROUTES
            .iter()
            .any(|(m, t)| *m == method.as_str() && *t == template);
    }
    // Least privilege: agents upload new originals and may read derived proxies/metadata,
    // but cannot bulk-download arbitrary raw originals from the archive.
    if role == Role::Agent
        && (method == Method::GET || method == Method::HEAD)
        && template == "/v1/contents/{cid}"
    {
        return false;
    }
    if role == Role::Admin || method == Method::GET || method == Method::HEAD {
        return true;
    }
    WRITES
        .iter()
        .find(|(m, t, _)| *m == method.as_str() && *t == template)
        .is_some_and(|(_, _, roles)| roles.contains(&role))
}

#[must_use]
pub fn public(method: &Method, template: &str) -> bool {
    PUBLIC
        .iter()
        .any(|(m, t)| *m == method.as_str() && *t == template)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every operation the API documents, as (METHOD, template).
    fn documented() -> Vec<(String, String)> {
        let doc = serde_json::to_value(crate::openapi()).unwrap();
        let mut out = Vec::new();
        for (path, item) in doc["paths"].as_object().unwrap() {
            for m in item.as_object().unwrap().keys() {
                if ["get", "put", "post", "delete", "patch", "head"].contains(&m.as_str()) {
                    out.push((m.to_uppercase(), path.clone()));
                }
            }
        }
        out
    }

    #[test]
    fn every_write_route_is_listed_and_every_listed_route_exists() {
        let doc = documented();
        for (m, p) in doc.iter().filter(|(m, _)| m != "GET") {
            assert!(
                WRITES.iter().any(|(wm, wp, _)| wm == m && wp == p),
                "{m} {p} is not in access::WRITES: decide who may call it"
            );
        }
        for (m, p, _) in WRITES {
            assert!(
                doc.iter().any(|(dm, dp)| dm == m && dp == p),
                "access::WRITES names {m} {p}, which the API does not have"
            );
        }
        for (m, p) in PUBLIC {
            assert!(doc.iter().any(|(dm, dp)| dm == m && dp == p), "{m} {p}");
        }
    }

    #[test]
    fn roles_by_route() {
        let post = Method::POST;
        // No prefix matching: a route that merely starts like an agent route is admin-only.
        assert!(allowed(Agent, &post, "/v1/ingests/{id}/seal"));
        assert!(!allowed(Agent, &post, "/v1/ingests-admin"));
        assert!(!allowed(Agent, &post, "/v1/views"));
        assert!(!allowed(Role::Reader, &post, "/v1/tags"));
        assert!(allowed(Worker, &Method::PUT, "/v1/derived/{cid}/{recipe}"));
        assert!(allowed(Worker, &Method::POST, "/v1/renders/{id}/fail"));
        assert!(!allowed(Agent, &Method::GET, "/v1/contents/{cid}"));
        assert!(allowed(Role::Reader, &Method::GET, "/v1/contents/{cid}"));
        assert!(allowed(Worker, &Method::GET, "/v1/contents/{cid}"));
        assert!(!allowed(Worker, &Method::PUT, "/v1/contents/{cid}"));
        assert!(!allowed(Verifier, &Method::DELETE, "/v1/contents/{cid}"));
        assert!(allowed(Role::Reader, &Method::GET, "/v1/hashlist"));
        assert!(allowed(Role::Admin, &post, "/v1/views"));
        // Least-privilege Role::Analyzer: allowed ONLY on /v1/jobs/analyze/*, NEVER blanket GET!
        assert!(allowed(Analyzer, &post, "/v1/jobs/analyze/claim"));
        assert!(allowed(
            Analyzer,
            &Method::GET,
            "/v1/jobs/analyze/{id}/input/{idx}"
        ));
        assert!(allowed(
            Analyzer,
            &Method::PUT,
            "/v1/jobs/analyze/{id}/result"
        ));
        assert!(!allowed(Analyzer, &Method::GET, "/v1/contents/{cid}"));
        assert!(!allowed(Analyzer, &Method::GET, "/v1/hashlist"));
        assert!(!allowed(Analyzer, &Method::GET, "/v1/events"));
        assert!(!allowed(Analyzer, &post, "/v1/proposals/{id}/accept"));
    }
}
