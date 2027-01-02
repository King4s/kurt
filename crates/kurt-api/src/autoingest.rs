// Fase 4 (feature 1): auto-ingest som in-process tokio-baggrundstask.
//
// Overlap-guard: en delt tokio::sync::Mutex<()> i AppState (ingest_lock) deles
// med den manuelle POST /api/agent/knowledge/ingest-route. Den manuelle route
// VENTER (lock().await) til et evt. koerende auto-tick er faerdigt; auto-tasken
// SKIPPER sit tick (try_lock-fejl -> skipped_ticks++) hvis nogen anden ingest
// koerer. Der koerer altsaa aldrig to ingests samtidig, og en manuel anmodning
// tabes aldrig.
//
// Panic-isolering: hvert tick koerer i sin egen indre tokio::spawn, og loopet
// awaiter JoinHandle'et. En panic i ingest faelder KUN det tick (logges +
// registreres som fejlet koersel) — loopet fortsaetter. running-flaget saettes
// via RAII (RunningGuard), saa det aldrig haenger paa true efter en panic.
//
// Interval: KURT_AUTO_INGEST_MINS (default 15; 0 = slaaet fra). Hvert auto-tick
// koerer changed_only=true (content_hash-skip goer et routine-tick billigt) og
// dry_run=false. Foerste koersel er +interval efter start — ikke ved boot, hvor
// embed-warmup m.m. allerede belaster processen.
//
// Status eksponeres i GET /api/agent/knowledge/stats som "auto_ingest".

use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub struct IngestStatus {
    pub enabled: bool,
    pub interval_mins: u64,
    running: AtomicBool,
    runs: AtomicU64,
    skipped_ticks: AtomicU64,
    last: std::sync::Mutex<Option<Value>>,
}

/// RAII-markering af "en ingest koerer nu": running=true ved begin(), false ved
/// Drop — ogsaa naar ingest-fremtiden panikker eller annulleres.
pub struct RunningGuard<'a>(&'a IngestStatus);

impl Drop for RunningGuard<'_> {
    fn drop(&mut self) {
        self.0.running.store(false, Ordering::Relaxed);
    }
}

impl IngestStatus {
    pub fn new(interval_mins: u64) -> Self {
        IngestStatus {
            enabled: interval_mins > 0,
            interval_mins,
            running: AtomicBool::new(false),
            runs: AtomicU64::new(0),
            skipped_ticks: AtomicU64::new(0),
            last: std::sync::Mutex::new(None),
        }
    }

    pub fn begin(&self) -> RunningGuard<'_> {
        self.running.store(true, Ordering::Relaxed);
        RunningGuard(self)
    }

    /// Registrerer en afsluttet ingest-koersel (auto ELLER manuel), saa
    /// "last_run" i stats altid viser den seneste koersel uanset trigger.
    pub fn record(&self, trigger: &str, res: &Result<Value, String>) {
        self.runs.fetch_add(1, Ordering::Relaxed);
        let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let entry = match res {
            Ok(v) => json!({ "at": at, "trigger": trigger, "ok": true, "result": v }),
            Err(e) => json!({ "at": at, "trigger": trigger, "ok": false, "error": e }),
        };
        if let Ok(mut g) = self.last.lock() {
            *g = Some(entry);
        }
    }

    pub fn to_json(&self) -> Value {
        let last = self.last.lock().ok().and_then(|g| g.clone());
        json!({
            "enabled": self.enabled,
            "interval_mins": self.interval_mins,
            "running": self.running.load(Ordering::Relaxed),
            "runs": self.runs.load(Ordering::Relaxed),
            "skipped_ticks": self.skipped_ticks.load(Ordering::Relaxed),
            "last_run": last,
        })
    }

    fn skip_tick(&self) {
        self.skipped_ticks.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn spawn_auto_ingest(st: crate::AppState) {
    if !st.ingest_status.enabled {
        eprintln!("[kurt-api] auto-ingest disabled (KURT_AUTO_INGEST_MINS=0)");
        return;
    }
    let mins = st.ingest_status.interval_mins;
    eprintln!("[kurt-api] auto-ingest every {mins} min (changed_only)");
    tokio::spawn(async move {
        let mut iv = tokio::time::interval(std::time::Duration::from_secs(mins * 60));
        iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        iv.tick().await; // interval() fyrer straks; konsumér, foerste koersel = +interval
        loop {
            iv.tick().await;
            match st.ingest_lock.try_lock() {
                Ok(_guard) => {
                    // Indre spawn isolerer panics: en panic i ingest faelder kun
                    // dette tick, ikke selve auto-ingest-loopet. _guard holdes
                    // over handle.await, saa manuel ingest stadig venter.
                    let st2 = st.clone();
                    let handle = tokio::spawn(async move {
                        let _running = st2.ingest_status.begin();
                        let res = crate::run_knowledge_ingest(&st2, false, true, true, false).await;
                        if let Err(e) = &res {
                            crate::log_err("auto-ingest", e);
                        }
                        st2.ingest_status.record("auto", &res);
                    });
                    if let Err(e) = handle.await {
                        crate::log_err("auto-ingest panic", &e);
                        st.ingest_status.record("auto", &Err(format!("ingest task panicked: {e}")));
                    }
                }
                Err(_) => st.ingest_status.skip_tick(), // en anden ingest koerer — spring dette tick over
            }
        }
    });
}
