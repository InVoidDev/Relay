//! Lightweight host metrics, read with one short command per sample.

use crate::machine::{FsResult, Machine};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Metrics {
    pub latency_ms: Option<f32>,
    /// Percentages; `None` where the host does not provide them.
    pub cpu: Option<f32>,
    pub mem: Option<f32>,
    pub disk: Option<f32>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CpuSample { busy: u64, total: u64 }

const SCRIPT: &str = "head -n1 /proc/stat 2>/dev/null; echo ==; grep -E '^(MemTotal|MemAvailable):' /proc/meminfo 2>/dev/null; echo ==; df -Pk / 2>/dev/null | tail -n1";

/// CPU usage is the average since `prev`, so no sleeping on the host.
pub async fn sample(m: &dyn Machine, prev: Option<CpuSample>) -> FsResult<(Metrics, Option<CpuSample>)> {
    Ok(parse(&m.exec(&crate::machine::Job::script(SCRIPT).limit(1 << 20).time(std::time::Duration::from_secs(30))).await?.text(), prev))
}

fn parse(text: &str, prev: Option<CpuSample>) -> (Metrics, Option<CpuSample>) {
    let mut part = text.split("==");
    let n: Vec<u64> = part.next().unwrap_or("").split_whitespace().skip(1).take(8).filter_map(|x| x.parse().ok()).collect();
    let cpu = (n.len() >= 5).then(|| CpuSample { total: n.iter().sum(), busy: n.iter().sum::<u64>() - n[3] - n[4] });
    let mem: Vec<f32> = part.next().unwrap_or("").lines().filter_map(|l| l.split_whitespace().nth(1)?.parse().ok()).collect();
    let disk = part.next().unwrap_or("").split_whitespace().find_map(|w| w.strip_suffix('%')?.parse().ok());
    let usage = prev.zip(cpu).filter(|(a, b)| b.total > a.total)
        .map(|(a, b)| 100.0 * b.busy.saturating_sub(a.busy) as f32 / (b.total - a.total) as f32);
    let mem = (mem.len() == 2 && mem[0] > 0.0).then(|| 100.0 * (1.0 - mem[1] / mem[0]));
    (Metrics { latency_ms: None, cpu: usage, mem, disk }, cpu)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_linux_and_tolerates_others() {
        let t = "cpu  200 0 100 700 0 0 0 0 0 0\n==\nMemTotal: 1000 kB\nMemAvailable: 250 kB\n==\n/dev/sda 10 5 5 42% /\n";
        let (m, c) = parse(t, Some(CpuSample { busy: 200, total: 800 }));
        assert_eq!(m, Metrics { latency_ms: None, cpu: Some(50.0), mem: Some(75.0), disk: Some(42.0) });
        assert_eq!(c.unwrap().total, 1000);
        assert_eq!(parse("==\n==\n", None).0, Metrics::default());
    }
}
