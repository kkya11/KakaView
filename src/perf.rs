use std::path::Path;
use std::sync::OnceLock;
use std::time::Instant;

fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("KAKAVIEW_PERF")
            .ok()
            .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
    })
}

pub fn mark(stage: &str, path: &Path, started: Instant) {
    if !enabled() {
        return;
    }
    let line = format!(
        "{}\t{}\t{}\t{} ms\n",
        chrono_like_now(),
        stage,
        path.display(),
        started.elapsed().as_millis()
    );
    let target = std::env::temp_dir().join("kakaview-perf.log");
    use std::io::Write;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(target)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

fn chrono_like_now() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}.{:03}", now.as_secs(), now.subsec_millis())
}
