//! The failure metric: streaks per 100 bash calls, per prompt version.

use crate::record::db::Db;
use std::fmt::Write;

/// Wilson 95% score interval for k successes out of n.
pub fn wilson(k: u64, n: u64) -> (f64, f64) {
    if n == 0 {
        return (0.0, 1.0);
    }
    let z = 1.959_963_984_540_054_f64;
    let n_f = n as f64;
    let p = k as f64 / n_f;
    let denom = 1.0 + z * z / n_f;
    let centre = p + z * z / (2.0 * n_f);
    let margin = z * ((p * (1.0 - p) / n_f) + z * z / (4.0 * n_f * n_f)).sqrt();
    (
        ((centre - margin) / denom).max(0.0),
        ((centre + margin) / denom).min(1.0),
    )
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct VersionMetrics {
    pub prompt_version: String,
    pub sessions: u64,
    pub bash_calls: u64,
    pub streaks: u64,
    pub failing_calls_in_streaks: u64,
    pub errors: u64,
    pub hard_failures: u64,
    pub struggle_events: u64,
    pub frustration_events: u64,
    pub triggers: Vec<(String, u64)>,
    pub interviews: u64,
    pub interviews_complete: u64,
}

impl VersionMetrics {
    pub fn streak_rate(&self) -> f64 {
        per100(self.streaks, self.bash_calls)
    }
    pub fn mean_streak_len(&self) -> f64 {
        if self.streaks == 0 {
            0.0
        } else {
            self.failing_calls_in_streaks as f64 / self.streaks as f64
        }
    }
    pub fn error_rate(&self) -> f64 {
        per100(self.errors, self.bash_calls)
    }
    pub fn hard_failure_rate(&self) -> f64 {
        per100(self.hard_failures, self.bash_calls)
    }
    pub fn struggle_rate(&self) -> f64 {
        per100(self.struggle_events, self.bash_calls)
    }
    pub fn frustration_rate(&self) -> f64 {
        per100(self.frustration_events, self.bash_calls)
    }
}

fn per100(k: u64, n: u64) -> f64 {
    if n == 0 {
        0.0
    } else {
        100.0 * k as f64 / n as f64
    }
}
/// Metrics per prompt version over chat sessions (denied calls excluded).
pub fn by_version(db: &Db) -> rusqlite::Result<Vec<VersionMetrics>> {
    let mut st = db.conn.prepare(
        "SELECT s.prompt_version,
                COUNT(DISTINCT s.session_id),
                COUNT(b.bash_call_id),
                COUNT(DISTINCT CASE WHEN b.streak_id IS NOT NULL THEN b.session_id || ':' || b.streak_id END),
                SUM(CASE WHEN b.streak_id IS NOT NULL THEN 1 ELSE 0 END),
                SUM(CASE WHEN b.is_error = 1 THEN 1 ELSE 0 END),
                SUM(CASE WHEN b.outcome NOT IN ('ok', 'nonzero') OR b.exit_code IN (126, 127) THEN 1 ELSE 0 END)
         FROM sessions s LEFT JOIN bash_calls b ON b.session_id = s.session_id AND b.outcome != 'denied'
         WHERE s.kind = 'chat'
         GROUP BY s.prompt_version ORDER BY MIN(s.started_at)",
    )?;
    let mut out: Vec<VersionMetrics> = st
        .query_map([], |r| {
            Ok(VersionMetrics {
                prompt_version: r.get(0)?,
                sessions: r.get::<_, i64>(1)? as u64,
                bash_calls: r.get::<_, i64>(2)? as u64,
                streaks: r.get::<_, i64>(3)? as u64,
                failing_calls_in_streaks: r.get::<_, Option<i64>>(4)?.unwrap_or(0) as u64,
                errors: r.get::<_, Option<i64>>(5)?.unwrap_or(0) as u64,
                hard_failures: r.get::<_, Option<i64>>(6)?.unwrap_or(0) as u64,
                ..Default::default()
            })
        })?
        .collect::<Result<_, _>>()?;
    for m in out.iter_mut() {
        let mut st = db.conn.prepare(
            "SELECT e.trigger, COUNT(*) FROM events e JOIN sessions s ON s.session_id = e.session_id
             WHERE s.kind = 'chat' AND s.prompt_version = ?1 GROUP BY e.trigger ORDER BY e.trigger",
        )?;
        m.triggers = st
            .query_map([&m.prompt_version], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64))
            })?
            .collect::<Result<_, _>>()?;
        let get = |t: &str| {
            m.triggers
                .iter()
                .find(|(k, _)| k == t)
                .map(|(_, v)| *v)
                .unwrap_or(0)
        };
        m.struggle_events = get("harness_struggle");
        m.frustration_events = get("user_bad") + get("user_frustration");
        let (n, c): (i64, i64) = db.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN i.status = 'complete' THEN 1 ELSE 0 END), 0)
             FROM interviews i JOIN events e ON e.feedback_id = i.feedback_id JOIN sessions s ON s.session_id = e.session_id
             WHERE s.kind = 'chat' AND s.prompt_version = ?1",
            [&m.prompt_version],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        m.interviews = n as u64;
        m.interviews_complete = c as u64;
    }
    Ok(out)
}

pub fn render(ms: &[VersionMetrics]) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "metric: failure streaks per 100 bash calls (chat sessions; denied calls excluded)\n"
    );
    let _ = writeln!(
        s,
        "{:<17} {:>8} {:>6} {:>8} {:>20} {:>9} {:>11} {:>11} {:>9} {:>10}",
        "prompt_version",
        "sessions",
        "calls",
        "streaks",
        "streak_rate [95%]",
        "mean_len",
        "error_rate",
        "hard_rate",
        "struggle",
        "frustr."
    );
    for m in ms {
        let (lo, hi) = wilson(m.streaks, m.bash_calls);
        let _ = writeln!(
            s,
            "{:<17} {:>8} {:>6} {:>8} {:>7.1} [{:>4.1}-{:>4.1}] {:>9.2} {:>11.1} {:>11.1} {:>9.2} {:>10.2}",
            m.prompt_version,
            m.sessions,
            m.bash_calls,
            m.streaks,
            m.streak_rate(),
            lo * 100.0,
            hi * 100.0,
            m.mean_streak_len(),
            m.error_rate(),
            m.hard_failure_rate(),
            m.struggle_rate(),
            m.frustration_rate()
        );
        let total: u64 = m.triggers.iter().map(|(_, v)| *v).sum();
        if total > 0 {
            let shares: Vec<String> = m
                .triggers
                .iter()
                .map(|(k, v)| format!("{k} {} ({:.0}%)", v, 100.0 * *v as f64 / total as f64))
                .collect();
            let _ = writeln!(s, "    triggers: {}", shares.join(", "));
        }
        if m.interviews > 0 {
            let _ = writeln!(
                s,
                "    interviews: {} ({:.0}% complete)",
                m.interviews,
                100.0 * m.interviews_complete as f64 / m.interviews as f64
            );
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wilson_known_values() {
        let (lo, hi) = wilson(5, 10);
        assert!((lo - 0.2366).abs() < 1e-3, "{lo}");
        assert!((hi - 0.7634).abs() < 1e-3, "{hi}");
        assert_eq!(wilson(0, 0), (0.0, 1.0));
        let (lo, _) = wilson(0, 10);
        assert_eq!(lo, 0.0);
    }

    /// The 2.00-for-3-calls bug: frustration and struggle are per 100 bash
    /// calls, like the other rates, not events-per-session (which can exceed 1).
    #[test]
    fn frustration_rate_is_per_100_bash_calls() {
        let m = VersionMetrics {
            sessions: 1,
            bash_calls: 3,
            streaks: 1,
            errors: 1,
            hard_failures: 1,
            struggle_events: 0,
            frustration_events: 2,
            ..Default::default()
        };
        assert!((m.frustration_rate() - 200.0 / 3.0).abs() < 1e-12);
        assert_eq!(m.struggle_rate(), 0.0);
        assert_eq!(m.streak_rate(), 100.0 / 3.0);
        assert_eq!(m.error_rate(), 100.0 / 3.0);
        let empty = VersionMetrics {
            sessions: 4,
            frustration_events: 7,
            struggle_events: 3,
            bash_calls: 0,
            ..Default::default()
        };
        assert_eq!(empty.frustration_rate(), 0.0);
        assert_eq!(empty.struggle_rate(), 0.0);
    }
}
