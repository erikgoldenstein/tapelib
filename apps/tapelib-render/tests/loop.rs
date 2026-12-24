//! The edit → render loop end to end (PLAN Phase 4 table), against an in-process server:
//! frame-numbered originals → proxies (travel first, then standard: the checkout switches
//! without renaming) → checkout → an OTIO on the checkout's proxies with trims, a timecode
//! start, a speed change and a gap → send → render from originals → every output frame is the
//! frame the OTIO states, and the independent ffmpeg reference render agrees. Unresolved and
//! VFR-without-rule references are refused; a render killed after a partial upload leaves
//! nothing in the library and is retried; a render of the proxies frames like the original.
#![allow(
    clippy::unwrap_used,
    clippy::too_many_lines,
    clippy::many_single_char_names
)]

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};
use tapelib_api::{Client, Role, pki};
use tapelib_core::id::ContentId;
use tapelib_core::protection::FailureDomain;
use tapelib_edit::Plan;
use tapelib_render::Renderer;
use tapelib_roundtrip::{fixtures, otio, strip};
use tapelib_server::config::{Config as ServerCfg, Fixity, LocationCfg, Tls};
use tapelib_store::projects::Checkout;

fn rt(v: f64, rate: f64) -> Value {
    json!({"OTIO_SCHEMA": "RationalTime.1", "rate": rate, "value": v})
}

fn clip(url: &str, start: f64, dur: f64, avail: f64, rate: f64, speed: Option<f64>) -> Value {
    let effects = speed.map_or(
        json!([]),
        |s| json!([{"OTIO_SCHEMA": "LinearTimeWarp.1", "effect_name": "", "time_scalar": s}]),
    );
    json!({
        "OTIO_SCHEMA": "Clip.2", "name": url,
        "source_range": {"OTIO_SCHEMA": "TimeRange.1", "start_time": rt(start, rate), "duration": rt(dur, rate)},
        "media_references": {"DEFAULT_MEDIA": {"OTIO_SCHEMA": "ExternalReference.1", "target_url": url,
            "available_range": {"OTIO_SCHEMA": "TimeRange.1", "start_time": rt(avail, rate), "duration": rt(100.0, rate)}}},
        "active_media_reference_key": "DEFAULT_MEDIA",
        "effects": effects
    })
}

fn timeline(children: Vec<Value>) -> Value {
    json!({"OTIO_SCHEMA": "Timeline.1", "name": "edit", "tracks": {"OTIO_SCHEMA": "Stack.1", "children": [
        {"OTIO_SCHEMA": "Track.1", "kind": "Video", "children": children}]}})
}

fn client(port: u16, p: &Path, who: &str) -> Client {
    Client::new(
        &format!("https://localhost:{port}"),
        &p.join("ca.pem"),
        &p.join(format!("{who}.pem")),
        &p.join(format!("{who}.key")),
    )
    .unwrap()
}

fn psnr(a: &Path, b: &Path) -> f64 {
    let out = Command::new("ffmpeg")
        .args(["-v", "info", "-i"])
        .arg(a)
        .arg("-i")
        .arg(b)
        .args([
            "-lavfi",
            "[0:v]scale=320:180[x];[1:v]scale=320:180[y];[x][y]psnr",
            "-f",
            "null",
            "-",
        ])
        .output()
        .unwrap();
    let s = String::from_utf8_lossy(&out.stderr);
    let avg = s
        .rsplit("average:")
        .next()
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    avg.parse().unwrap_or(f64::INFINITY)
}

#[test]
fn checkout_send_render_is_frame_accurate() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path().join("pki");
    pki::init(&p, "test").unwrap();
    pki::issue(
        &p,
        None,
        "localhost",
        &["localhost".into()],
        &p.join("server"),
    )
    .unwrap();
    pki::issue(&p, Some(Role::Worker), "gpu", &[], &p.join("gpu")).unwrap();
    pki::issue(&p, Some(Role::Agent), "laptop", &[], &p.join("laptop")).unwrap();

    let m = fixtures::generate(&t.path().join("fx"), 4).unwrap();
    let cfg = ServerCfg {
        listen: "127.0.0.1:0".into(),
        root: t.path().join("nas"),
        location: LocationCfg {
            id: "nas".into(),
            device: "nas".into(),
            domain: FailureDomain::Home,
            max_age_days: 7,
            store: "local".into(),
        },
        numcopies: 2,
        tls: Tls {
            ca: p.join("ca.pem"),
            ca_cert: None,
            ca_key: None,
            cert: p.join("server.pem"),
            key: p.join("server.key"),
            revoked: vec![],
            revoked_file: None,
            trusted_proxies: vec![],
        },
        immutability: "none".into(),
        fixity: Fixity {
            interval_s: 0,
            ..Fixity::default()
        },
        analysis: tapelib_server::config::Analysis {
            interval_s: 0,
            ..Default::default()
        },
        locations: vec![],
    };
    let mut archive = tapelib_server::open_archive(&cfg).unwrap();
    let src = tapelib_source_folder::FolderSource::new(t.path().join("fx/originals"), "card")
        .assume_read_only();
    tapelib_ingest::ingest(
        &mut [&mut archive as &mut dyn tapelib_ingest::Target],
        &src,
        &tapelib_core::event::AgentClock::default(),
    )
    .unwrap();
    archive.probe_new().unwrap();
    let root = cfg.root.clone();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (stop, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let th = std::thread::spawn(move || {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(tapelib_server::serve(cfg, archive, tx, async {
                let _ = stop_rx.await;
            }))
            .unwrap();
    });
    let port = rx.blocking_recv().unwrap().port();
    let server = |who: &str| tapelib_worker::Server {
        url: format!("https://localhost:{port}"),
        ca: p.join("ca.pem"),
        cert: p.join(format!("{who}.pem")),
        key: p.join(format!("{who}.key")),
    };
    let proxies = |recipe: &str| {
        let w = tapelib_worker::Worker::new(tapelib_worker::Config {
            server: server("gpu"),
            scratch: t.path().join("wscratch"),
            recipes: vec![recipe.into()],
            interval_s: 0,
            concurrency: tapelib_worker::Concurrency::default(),
        })
        .unwrap();
        let pass = w.pass().unwrap();
        assert_eq!(pass.made, 3, "{pass:?}");
    };

    // Content IDs by original file name.
    let laptop = client(port, &p, "laptop");
    let clips: Vec<Value> = laptop.get("/v1/clips").unwrap();
    let id_of = |name: &str| -> ContentId {
        serde_json::from_value(
            clips
                .iter()
                .find(|c| c["primary"].as_str().unwrap().ends_with(name))
                .unwrap()["id"]
                .clone(),
        )
        .unwrap()
    };
    let (a, b, v) = (id_of("A001.mov"), id_of("B002.mov"), id_of("PXL_C003.mp4"));
    let q = format!("/v1/checkout?contents={a},{b},{v}");

    // Travel proxies only: the checkout uses them; then standard ones replace them under the
    // same file names (4.1, offline checkout after a travel ingest).
    proxies("h264-gop12-quarter");
    let travel: Checkout = laptop.get(&q).unwrap();
    assert!(
        travel
            .items
            .iter()
            .all(|i| i.recipe == "h264-gop12-quarter")
            && travel.missing.is_empty()
    );
    proxies("h264-gop12-half");
    let co: Checkout = laptop.get(&q).unwrap();
    assert!(co.items.iter().all(|i| i.recipe == "h264-gop12-half"));
    assert_eq!(
        co.items.iter().map(|i| &i.file_name).collect::<Vec<_>>(),
        travel
            .items
            .iter()
            .map(|i| &i.file_name)
            .collect::<Vec<_>>()
    );
    let work = t.path().join("work");
    std::fs::create_dir(&work).unwrap();
    for i in &co.items {
        laptop
            .download(
                &format!("/v1/derived/{}/{}", i.content, i.recipe),
                &work.join(&i.file_name),
            )
            .unwrap();
    }
    std::fs::write(
        work.join("manifest.json"),
        serde_json::to_vec_pretty(&co).unwrap(),
    )
    .unwrap();
    let url = |c: ContentId| {
        format!(
            "file://{}",
            work.join(&co.items.iter().find(|i| i.content == c).unwrap().file_name)
                .display()
        )
    };

    // The edit, on the proxies (timecodes: A001 01:00:00:00, B002 02:00:00:00).
    let edit = timeline(vec![
        clip(&url(a), 90_010.0, 30.0, 90_000.0, 25.0, None),
        json!({"OTIO_SCHEMA": "Gap.1", "source_range": {"OTIO_SCHEMA": "TimeRange.1", "start_time": rt(0.0, 25.0), "duration": rt(5.0, 25.0)}}),
        clip(&url(b), 180_050.0, 20.0, 180_000.0, 25.0, Some(2.0)),
        clip(&url(a), 90_000.0, 3.0, 90_000.0, 25.0, None),
    ]);

    // Refused loudly, nothing stored: a non-tapelib reference, and the VFR source at 25 fps
    // while its proxies declare another timebase.
    let foreign = timeline(vec![clip(
        "file:///Users/x/Movies/holiday.mov",
        0.0,
        10.0,
        0.0,
        25.0,
        None,
    )]);
    let e = laptop
        .post_json::<_, Value>("/v1/projects?format=otio&name=foreign", &foreign)
        .unwrap_err()
        .to_string();
    assert!(e.contains("not a tapelib proxy"), "{e}");
    let vfr_made = &co.items.iter().find(|i| i.content == v).unwrap().made;
    assert_eq!(vfr_made["conformed_vfr"], json!(true));
    let f = vfr_made["fps"].as_array().unwrap();
    let tb = f[0].as_f64().unwrap() / f[1].as_f64().unwrap();
    assert!(
        (tb - 25.0).abs() > 0.01,
        "fixture VFR timebase must differ from 25 ({tb})"
    );
    let e = laptop
        .post_json::<_, Value>(
            "/v1/projects?format=otio&name=vfr",
            &timeline(vec![clip(&url(v), 0.0, 10.0, 0.0, 25.0, None)]),
        )
        .unwrap_err()
        .to_string();
    assert!(e.contains("variable-frame-rate"), "{e}");
    let ps: Vec<Value> = laptop.get("/v1/projects").unwrap();
    assert_eq!(ps, Vec::<Value>::new());

    // Send through the laptop's drop folder (J5): the edit goes, the foreign one is set aside
    // with the reason. With the rule (the declared timebase) the VFR edit is accepted too.
    let drop = tapelib_agent::config::Send {
        drop: t.path().join("send"),
        edl_rate: None,
        settle_s: 0,
    };
    std::fs::create_dir_all(&drop.drop).unwrap();
    std::fs::write(
        drop.drop.join("edit.otio"),
        serde_json::to_vec(&edit).unwrap(),
    )
    .unwrap();
    std::fs::write(
        drop.drop.join("holiday.otio"),
        serde_json::to_vec(&foreign).unwrap(),
    )
    .unwrap();
    let r = tapelib_agent::send::scan(&drop, Some(&laptop)).unwrap();
    assert_eq!(r.len(), 2, "{r:?}");
    assert!(
        matches!(&r[0], tapelib_agent::send::Dropped::Sent { file, .. } if file == "edit.otio"),
        "{r:?}"
    );
    let why = std::fs::read_to_string(drop.drop.join("rejected/holiday.otio.txt")).unwrap();
    assert!(why.contains("not a tapelib proxy"), "{why}");
    assert_eq!(
        tapelib_agent::send::scan(&drop, Some(&laptop)).unwrap(),
        vec![]
    );
    let sent: Value =
        serde_json::from_slice(&std::fs::read(drop.drop.join("sent/edit.otio.json")).unwrap())
            .unwrap();
    let project: ContentId = serde_json::from_value(sent["project"].clone()).unwrap();
    assert_eq!(sent["assets"], json!([a, b]));
    let vfr_ok: Value = laptop
        .post_json(
            "/v1/projects?format=otio&name=vfr-ok",
            &timeline(vec![clip(&url(v), 0.0, 20.0, 0.0, tb, None)]),
        )
        .unwrap();

    // A render killed after a partial upload: nothing in the library, the job stays open.
    let gpu = client(port, &p, "gpu");
    let partial = t.path().join("partial");
    std::fs::write(&partial, b"half a render").unwrap();
    gpu.put_file(&format!("/v1/renders/{project}"), &partial)
        .unwrap();
    assert!(!root.join("derived/render").exists());
    let jobs: Vec<ContentId> = gpu.get("/v1/jobs/renders").unwrap();
    assert_eq!(jobs.len(), 2);

    // Render from originals.
    let r = tapelib_render::Worker::new(tapelib_render::Config {
        server: tapelib_render::Server {
            url: format!("https://localhost:{port}"),
            ca: p.join("ca.pem"),
            cert: p.join("gpu.pem"),
            key: p.join("gpu.key"),
        },
        scratch: t.path().join("rscratch"),
        renderer: "native".into(),
        recipe: "h264-intra-half".into(),
        width: 640,
        height: 360,
        interval_s: 0,
    })
    .unwrap();
    let pass = r.pass().unwrap();
    assert_eq!(pass.rendered, 2, "{pass:?}");
    assert_eq!(r.pass().unwrap(), tapelib_render::Pass::default());
    let ours = t.path().join("ours.mov");
    laptop
        .download(&format!("/v1/renders/{project}"), &ours)
        .unwrap();
    let rendered = strip::decode_video(&ours).unwrap();

    // Expected frames from the OTIO itself, over the originals (conformed by path).
    let originals: BTreeMap<ContentId, &fixtures::Asset> =
        [(a, &m.assets[0]), (b, &m.assets[1]), (v, &m.assets[2])]
            .into_iter()
            .collect();
    let mut conformed = edit.clone();
    otio::walk_refs(&mut conformed, &mut |r| {
        let u = r["target_url"].as_str().unwrap().to_owned();
        let tag = tapelib_edit::tag_of(&u).unwrap();
        let (_, asset) = originals
            .iter()
            .find(|(c, _)| tapelib_edit::asset_tag(c) == tag)
            .unwrap();
        r["target_url"] = json!(format!("file://{}", asset.original.display()));
    });
    let items = otio::items(&conformed).unwrap();
    let expected = otio::expected(&items, &m, &|x| otio::frame_times(&x.original)).unwrap();
    let vr = otio::verify(&expected.frames, &rendered);
    assert_eq!(
        (vr.matching, vr.expected, vr.rendered),
        (58, 58, 58),
        "{:?}",
        vr.first_mismatches
    );

    // The independent reference render agrees frame by frame.
    let reference = t.path().join("reference.mov");
    otio::reference_render(&items, &reference).unwrap();
    let theirs = strip::decode_video(&reference).unwrap();
    assert_eq!(otio::verify(&theirs, &rendered).matching, 58);

    // VFR render at the declared timebase: the frames the timestamp rule selects.
    let vfr_project: ContentId = serde_json::from_value(vfr_ok["project"].clone()).unwrap();
    let vfr_out = t.path().join("vfr.mov");
    laptop
        .download(&format!("/v1/renders/{vfr_project}"), &vfr_out)
        .unwrap();
    let vfr_frames = strip::decode_video(&vfr_out).unwrap();
    let vfr_tl = timeline(vec![clip(
        &format!("file://{}", m.assets[2].original.display()),
        0.0,
        20.0,
        0.0,
        tb,
        None,
    )]);
    let vfr_items = otio::items(&vfr_tl).unwrap();
    let vfr_expected = otio::expected(&vfr_items, &m, &|x| otio::frame_times(&x.original)).unwrap();
    let vv = otio::verify(&vfr_expected.frames, &vfr_frames);
    assert_eq!(vv.matching, 20, "{:?}", vv.first_mismatches);

    let projects: Vec<Value> = laptop.get("/v1/projects").unwrap();
    assert_eq!(projects.len(), 2);

    // A render of the proxies frames like the original render (same plan, other inputs).
    let plan: Plan = gpu.get(&format!("/v1/projects/{project}/plan")).unwrap();

    // The same edit as a CMX EDL (source timecodes; the originals' start timecodes come from
    // their probes) and as FCP7 XML plans identically.
    let name = |c: ContentId| {
        co.items
            .iter()
            .find(|i| i.content == c)
            .unwrap()
            .file_name
            .clone()
    };
    let edl = format!(
        "TITLE: edit\nFCM: NON-DROP FRAME\n\n001  A001     V     C        01:00:00:10 01:00:01:15 01:00:00:00 01:00:01:05\n* FROM CLIP NAME: {}\n\n002  B002     V     C        02:00:02:00 02:00:03:15 01:00:01:10 01:00:02:05\nM2   B002       050.0                02:00:02:00\n* FROM CLIP NAME: {}\n\n003  A001     V     C        01:00:00:00 01:00:00:03 01:00:02:05 01:00:02:08\n* FROM CLIP NAME: {}\n",
        name(a),
        name(b),
        name(a)
    );
    let sent_edl: Value = laptop
        .post_bytes("/v1/projects?format=edl:25&name=edit-edl", edl.into_bytes())
        .unwrap();
    let edl_plan: Plan = gpu
        .get(&format!(
            "/v1/projects/{}/plan",
            sent_edl["project"].as_str().unwrap()
        ))
        .unwrap();
    assert_eq!(
        edl_plan.segments, plan.segments,
        "EDL and OTIO plan the same render"
    );
    let clipitem = |c: ContentId, start: u32, end: u32, inp: u32, out: u32| {
        format!(
            "<clipitem><rate><timebase>25</timebase></rate><start>{start}</start><end>{end}</end><in>{inp}</in><out>{out}</out><file><pathurl>{}</pathurl></file></clipitem>",
            url(c)
        )
    };
    let xml = format!(
        "<?xml version=\"1.0\"?><!DOCTYPE xmeml><xmeml version=\"4\"><sequence><rate><timebase>25</timebase></rate><media><video><track>{}{}{}</track></video></media></sequence></xmeml>",
        clipitem(a, 0, 30, 10, 40),
        clipitem(b, 35, 55, 50, 90),
        clipitem(a, 55, 58, 0, 3)
    );
    let sent_xml: Value = laptop
        .post_bytes("/v1/projects?format=fcp7&name=edit-xml", xml.into_bytes())
        .unwrap();
    let xml_plan: Plan = gpu
        .get(&format!(
            "/v1/projects/{}/plan",
            sent_xml["project"].as_str().unwrap()
        ))
        .unwrap();
    assert_eq!(
        xml_plan.segments, plan.segments,
        "FCP7 XML and OTIO plan the same render"
    );
    let on_proxies: BTreeMap<ContentId, std::path::PathBuf> = co
        .items
        .iter()
        .map(|i| (i.content, work.join(&i.file_name)))
        .collect();
    let proxy_render = t.path().join("proxy-render.mov");
    tapelib_render::Native {
        recipe: "h264-intra-half".into(),
        width: 640,
        height: 360,
    }
    .render(&plan, &on_proxies, &proxy_render)
    .unwrap();
    let db = psnr(&ours, &proxy_render);
    assert!(db > 25.0, "proxy render vs original render PSNR {db} dB");

    // The fake renderer covers the same plan without decoding.
    let fake_out = t.path().join("fake.json");
    tapelib_render::Fake
        .render(&plan, &on_proxies, &fake_out)
        .unwrap();
    let fake: Value = serde_json::from_slice(&std::fs::read(&fake_out).unwrap()).unwrap();
    assert_eq!(fake["frames"].as_array().unwrap().len(), 58);

    let _ = stop.send(());
    th.join().unwrap();
}
