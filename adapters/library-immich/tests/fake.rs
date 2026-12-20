//! Against a fake Immich (its search and asset endpoints): independent mode writes nothing,
//! push mode writes only untouched assets, and an API key is sent.
#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::routing::{post, put};
use axum::{Json, Router};
use serde_json::{Value, json};
use tapelib_library_immich::{Config, Immich, Item, Mode, Outcome};

type Db = Arc<Mutex<BTreeMap<String, (String, String)>>>; // path -> (id, date)

async fn search(State(db): State<Db>, h: HeaderMap, Json(q): Json<Value>) -> Json<Value> {
    assert_eq!(h.get("x-api-key").unwrap(), "k");
    let p = q["originalPath"].as_str().unwrap();
    let items: Vec<Value> = db
        .lock()
        .unwrap()
        .get(p)
        .map(|(id, d)| json!({"id": id, "originalPath": p, "exifInfo": {"dateTimeOriginal": d}}))
        .into_iter()
        .collect();
    Json(json!({"assets": {"items": items}}))
}

async fn update(State(db): State<Db>, Path(id): Path<String>, Json(b): Json<Value>) -> Json<Value> {
    // "R…" assets live in a library Immich cannot write a sidecar to: the edit does not stick.
    if id.starts_with('R') {
        return Json(json!({}));
    }
    for v in db.lock().unwrap().values_mut() {
        if v.0 == id {
            b["dateTimeOriginal"].as_str().unwrap().clone_into(&mut v.1);
        }
    }
    Json(json!({}))
}

#[test]
fn compares_and_pushes_only_untouched() {
    let db: Db = Arc::new(Mutex::new(BTreeMap::new()));
    db.lock().unwrap().insert(
        "/mnt/tapelib/originals/a.mov".into(),
        ("A".into(), "2024-01-01T10:00:00Z".into()),
    );
    db.lock().unwrap().insert(
        "/mnt/tapelib/originals/b.mov".into(),
        ("B".into(), "2020-05-05T05:05:05Z".into()),
    );
    db.lock().unwrap().insert(
        "/mnt/tapelib/originals/ro/d.mov".into(),
        ("R1".into(), "2024-03-03T10:00:00Z".into()),
    );
    let rt = tokio::runtime::Runtime::new().unwrap();
    let l = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let port = l.local_addr().unwrap().port();
    let app = Router::new()
        .route("/api/search/metadata", post(search))
        .route("/api/assets/{id}", put(update))
        .with_state(db.clone());
    rt.spawn(async move { axum::serve(l, app).await.unwrap() });

    let items = vec![
        Item {
            content: "a".into(),
            path: "originals/a.mov".into(),
            base: Some("2024-01-01T10:00:00Z".parse().unwrap()),
            tapelib: Some("2024-01-01T09:00:00Z".parse().unwrap()),
        },
        Item {
            content: "b".into(),
            path: "originals/b.mov".into(),
            base: Some("2024-02-02T10:00:00Z".parse().unwrap()),
            tapelib: Some("2024-02-02T09:00:00Z".parse().unwrap()),
        },
        Item {
            content: "c".into(),
            path: "originals/c.mov".into(),
            base: None,
            tapelib: None,
        },
        Item {
            content: "d".into(),
            path: "originals/ro/d.mov".into(),
            base: Some("2024-03-03T10:00:00Z".parse().unwrap()),
            tapelib: Some("2024-03-03T09:00:00Z".parse().unwrap()),
        },
    ];
    let cfg = |mode| Config {
        url: format!("http://127.0.0.1:{port}"),
        api_key: "k".into(),
        path_prefix: "/mnt/tapelib".into(),
        mode,
        tolerance_s: 1,
        library: tapelib_library_immich::Library::Originals,
        verify_after_s: 0,
    };
    let mut pushed = BTreeMap::new();
    let r = Immich::new(cfg(Mode::Independent))
        .unwrap()
        .run(&items, &mut pushed)
        .unwrap();
    assert!(matches!(
        r[0].1,
        Outcome::Differs {
            edited_in_immich: false,
            ..
        }
    ));
    assert!(matches!(
        r[1].1,
        Outcome::Differs {
            edited_in_immich: true,
            ..
        }
    ));
    assert_eq!(r[2].1, Outcome::NotInImmich);
    assert_eq!(
        db.lock().unwrap()["/mnt/tapelib/originals/a.mov"].1,
        "2024-01-01T10:00:00Z",
        "independent writes nothing"
    );

    let r = Immich::new(cfg(Mode::TapelibToImmich))
        .unwrap()
        .run(&items, &mut pushed)
        .unwrap();
    assert!(matches!(r[0].1, Outcome::Pushed { .. }));
    assert!(matches!(
        r[1].1,
        Outcome::Differs {
            edited_in_immich: true,
            ..
        }
    ));
    assert_eq!(
        db.lock().unwrap()["/mnt/tapelib/originals/a.mov"].1,
        "2024-01-01T09:00:00Z"
    );
    assert_eq!(
        db.lock().unwrap()["/mnt/tapelib/originals/b.mov"].1,
        "2020-05-05T05:05:05Z",
        "an Immich edit is left alone"
    );
    assert!(
        matches!(r[3].1, Outcome::Reverted { .. }),
        "a push Immich did not keep is reported, not counted: {:?}",
        r[3].1
    );
    assert!(!pushed.contains_key("d"), "and not remembered as pushed");
    let again = Immich::new(cfg(Mode::TapelibToImmich))
        .unwrap()
        .run(&items, &mut pushed)
        .unwrap();
    assert_eq!(again[0].1, Outcome::Same);
    assert!(matches!(again[3].1, Outcome::Reverted { .. }));
}
