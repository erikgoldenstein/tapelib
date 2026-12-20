//! `tapelib notify`: a user-session service that tells the person what happened to their
//! footage (sealed, safe to format, failed, fixity failure, render ready) as desktop
//! notifications and/or webhook posts. Reconnects forever; changes made while it was away are
//! announced on reconnect.

use std::time::Duration;

use tapelib_api::Client;
use tapelib_api::notify::{Note, Record, Watch, Webhook};

pub fn run(
    c: &Client,
    desktop: bool,
    webhooks: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    let d = desktop.then(tapelib_notify_desktop::Desktop::session);
    let hooks = webhooks
        .iter()
        .map(|u| Webhook::new(u))
        .collect::<Result<Vec<_>, _>>()?;
    let tell = |n: &Note| {
        eprintln!("tapelib notify: {}: {}", n.title, n.body);
        if let Some(d) = &d {
            let _ = d.send(&n.title, &n.body, n.urgent);
        }
        for h in &hooks {
            h.send(n);
        }
    };
    let mut watch: Option<Watch> = None;
    let mut backoff = 1u64;
    loop {
        let r = (|| -> tapelib_ingest::Result<()> {
            let events = c.events()?;
            let now = c.ingests()?;
            match &mut watch {
                None => watch = Some(Watch::new(&now)),
                Some(w) => w.levels(&now).iter().for_each(tell),
            }
            backoff = 1;
            let w = watch
                .as_mut()
                .ok_or_else(|| tapelib_ingest::Error::Target("unreachable".into()))?;
            for (ev, data) in events {
                let reread = match ev.as_str() {
                    "journal" => match serde_json::from_str::<Record>(&data) {
                        Ok(r) => {
                            w.record(&r).iter().for_each(tell);
                            Watch::affects_levels(&r)
                        }
                        Err(_) => false,
                    },
                    // Missed events: the levels still tell the truth.
                    "lagged" => true,
                    _ => false,
                };
                if reread {
                    w.levels(&c.ingests()?).iter().for_each(tell);
                }
            }
            Ok(())
        })();
        if let Err(e) = r {
            eprintln!("tapelib notify: {e}; reconnecting in {backoff}s");
        }
        std::thread::sleep(Duration::from_secs(backoff));
        backoff = (backoff * 2).min(60);
    }
}
