//! Process-local tile production and storage diagnostics.
use axum::{Json, http::header, response::IntoResponse};
use serde_json::json;
use std::{
    sync::{LazyLock, Mutex},
    time::Instant,
};

#[derive(Clone, Copy, Default)]
struct Counts {
    second: u64,
    tiles: u64,
    bytes: u64,
    unknown_size: u64,
}

impl Counts {
    fn record(&mut self, bytes: Option<u64>) {
        self.tiles += 1;
        self.bytes += bytes.unwrap_or(0);
        self.unknown_size += u64::from(bytes.is_none());
    }
}

const SECONDS: usize = 60;
struct Traffic {
    start: Instant,
    total: Counts,
    recent: [Counts; SECONDS],
}

static TRAFFIC: LazyLock<Mutex<Traffic>> = LazyLock::new(|| {
    Mutex::new(Traffic {
        start: Instant::now(),
        total: Counts::default(),
        recent: [Counts::default(); SECONDS],
    })
});

pub(crate) fn record_tile(bytes: Option<u64>) {
    let mut t = TRAFFIC.lock().unwrap_or_else(|e| e.into_inner());
    let second = t.start.elapsed().as_secs();
    let slot = &mut t.recent[(second % SECONDS as u64) as usize];
    if slot.second != second {
        *slot = Counts {
            second,
            ..Counts::default()
        };
    }
    slot.record(bytes);
    t.total.record(bytes);
}

pub(crate) async fn throughput() -> impl IntoResponse {
    let tiles = {
        let t = TRAFFIC.lock().unwrap_or_else(|e| e.into_inner());
        let now = t.start.elapsed().as_secs();
        let window = t
            .recent
            .iter()
            .filter(|v| now.saturating_sub(v.second) < SECONDS as u64);
        let (count, bytes) = window.fold((0, 0), |(n, b), v| (n + v.tiles, b + v.bytes));
        json!({"totalTiles":t.total.tiles,"totalEncodedBytes":t.total.bytes,"unknownSizeTiles":t.total.unknown_size,
            "windowSeconds":SECONDS,"windowTiles":count,"windowEncodedBytes":bytes,
            "tilesPerSecond":count as f64/SECONDS as f64,"encodedBytesPerSecond":bytes as f64/SECONDS as f64})
    };
    let profiles = crate::read_policy::observations();
    let mut reads = 0;
    let mut bytes = 0;
    let sources = profiles.into_iter().map(|(id,p)| {
        reads += p.samples;
        bytes += p.bytes;
        (id,json!({"sampledReads":p.samples,"sampledBytes":p.bytes,"latencyMs":p.latency_ms,
            "effectiveBytesPerSecond":p.effective_bytes_per_second,"bodyBytesPerSecond":p.body_bytes_per_second,
            "aggregateBytesPerSecond":p.aggregate_bytes_per_second,"activeReads":p.active_reads,
            "activePreparations":p.active_preparations,"admissionWaits":p.admission_waits}))
    }).collect::<serde_json::Map<_,_>>();
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"tiles":tiles,"sampledSourceReads":reads,
        "sampledSourceBytes":bytes,"sources":sources})),
    )
}

pub(crate) async fn caching() -> impl IntoResponse {
    let mut caches = crate::resources::cache_rows();
    for row in &mut caches {
        if let Some(occupancy) = row["occupancy"].as_object_mut() {
            occupancy.remove("persistence_location");
        }
    }
    let shared = crate::shared_cache::diagnostics();
    let mut external = serde_json::Map::new();
    for name in [
        "configured",
        "hits",
        "misses",
        "fills",
        "failures",
        "droppedFills",
        "sentBytes",
        "receivedBytes",
        "pendingFillBytes",
    ] {
        if let Some(value) = shared.get(name) {
            external.insert(name.into(), value.clone());
        }
    }
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"caches":caches,"externalCache":external,
        "learning":crate::cache_learning::diagnostics()})),
    )
}
