//! Per-user discovery is independent of project and cache paths. Each random
//! incarnation holds its own lease. A dead process leaves only inert metadata.
use super::*;
use std::{
    fs,
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use willow_abi::environment::Setting;

pub(super) const TICK: Duration = Duration::from_secs(3);
const MIB: u64 = 1 << 20;

fn limits(seconds: Option<u64>, mib: Option<u64>) -> (Duration, u64) {
    (
        Duration::from_secs(seconds.unwrap_or(30 * 60)),
        mib.and_then(|v| v.checked_mul(MIB)).unwrap_or(1024 * MIB),
    )
}
pub(super) fn configuration() -> (Duration, u64) {
    let read = |setting: Setting| setting.os()?.to_str()?.parse().ok();
    limits(
        read(Setting::DaemonIdleSeconds),
        read(Setting::DaemonMemoryMb),
    )
}
fn registry() -> Result<PathBuf> {
    let path = std::env::home_dir()
        .filter(|p| p.is_absolute())
        .context("missing user home")?
        .join(".willow-owners-v1");
    private_directory(&path)?;
    Ok(path)
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}
fn root(path: &Path) -> PathBuf {
    crate::project::find_project_manifest(path).map_or_else(|| path.to_owned(), |(_, dir)| dir)
}

#[derive(Serialize, Deserialize)]
struct Entry {
    endpoint: Endpoint,
    project: Option<PathBuf>,
    bytes: u64,
    budget: u64,
    used: u64,
    generation: u64,
    busy: bool,
}

pub(super) struct Registration {
    _lease: HeldLock,
    path: PathBuf,
    entry: Entry,
}
fn cleanup(path: &Path) {
    for ext in ["json", "tmp", "evict", "marking", "lease"] {
        let _ = fs::remove_file(path.with_extension(ext));
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        cleanup(&self.path);
    }
}
impl Registration {
    pub(super) fn join(endpoint: &Endpoint) -> Result<Self> {
        Self::join_at(endpoint, &registry()?)
    }
    fn join_at(endpoint: &Endpoint, directory: &Path) -> Result<Self> {
        let path = directory.join(&endpoint.token);
        let lease = File::create_new(path.with_extension("lease"))?;
        lease.try_lock()?;
        let registration = Self {
            _lease: HeldLock(lease),
            path,
            entry: Entry {
                endpoint: endpoint.clone(),
                project: None,
                budget: configuration().1,
                bytes: 0,
                used: now(),
                generation: 0,
                busy: true,
            },
        };
        registration.publish()?;
        Ok(registration)
    }

    fn publish(&self) -> Result<()> {
        let tmp = self.path.with_extension("tmp");
        let mut file = File::create_new(&tmp)?;
        file.write_all(&serde_json::to_vec(&self.entry)?)?;
        drop(file);
        fs::rename(tmp, self.path.with_extension("json"))?;
        Ok(())
    }

    pub(super) fn matches(&self, project: Option<&Path>) -> bool {
        project.is_none() || self.entry.project.as_deref() == project
    }
    pub(super) fn begin(&mut self, check: Option<&Check>) -> Result<()> {
        if let Some(check) = check {
            let dir = check
                .project
                .as_deref()
                .or_else(|| Path::new(&check.source).parent())
                .context("invalid project root")?;
            self.entry.project = Some(root(dir));
        }
        self.entry.busy = true;
        self.entry.generation += 1;
        self.publish()
    }
    /// Test owners share the test process, whose resident size reflects every
    /// concurrently running test rather than the owner's own state.
    #[cfg(test)]
    pub(super) fn unbounded(&mut self) {
        self.entry.budget = u64::MAX;
    }
    pub(super) fn finish(&mut self) -> Result<bool> {
        self.entry.used = now();
        self.entry.busy = false;
        self.entry.bytes = memory::resident().context("owner memory unavailable")?;
        self.publish()?;
        Ok(self.entry.bytes > self.entry.budget)
    }
    // Only one idle owner scans the registry per interval. A busy owner need
    // never wait on the sweep lock, or another owner's transport.
    pub(super) fn retire(&self) -> Result<bool> {
        self.poll(now(), memory::pressure)
    }
    fn poll(&self, time: u64, pressure: impl FnOnce() -> Option<u64>) -> Result<bool> {
        let directory = self.path.parent().context("registry directory")?;
        let mut sweep = open_lock(&directory.join("sweep.lock"))?;
        if sweep.try_lock().is_ok() {
            let mut stamp = [0; 8];
            let last = sweep
                .read_exact(&mut stamp)
                .map(|()| u64::from_le_bytes(stamp))
                .unwrap_or_default();

            if last > time || time - last >= TICK.as_nanos() as u64 {
                use std::io::Seek;
                sweep.rewind()?;
                sweep.write_all(&time.to_le_bytes())?;
                let mut owners = entries(directory)?;
                for victim in victims(&mut owners, pressure().unwrap_or(0)) {
                    let marker = directory
                        .join(&victim.endpoint.token)
                        .with_extension("evict");
                    let tmp = marker.with_extension("marking");
                    // Only the sweep lock owner writes this private slot.
                    let _ = fs::remove_file(&tmp);
                    if File::create_new(&tmp)
                        .and_then(|mut f| f.write_all(&victim.generation.to_le_bytes()))
                        .is_ok()
                    {
                        let _ = fs::rename(tmp, marker);
                    }
                }
            }
        }
        drop(sweep);
        let marker = self.path.with_extension("evict");
        if let Ok(bytes) = crate::regular_file::read_bounded(&marker, 8) {
            let _ = fs::remove_file(marker);
            return Ok(bytes == self.entry.generation.to_le_bytes());
        }
        Ok(false)
    }
}

// A client with a lower configured cap cannot be defeated by another owner
// using the default. Active requests count towards the target but finish first.
fn victims(owners: &mut Vec<Entry>, pressure: u64) -> impl Iterator<Item = &Entry> {
    let budget = owners.iter().map(|e| e.budget).min().unwrap_or(0);
    let total = owners
        .iter()
        .fold(0u64, |sum, e| sum.saturating_add(e.bytes));
    let mut excess = total.saturating_sub(budget).max(pressure);
    owners.retain(|e| !e.busy);
    if excess > 0 {
        owners.sort_unstable_by(|a, b| {
            a.used
                .cmp(&b.used)
                .then(a.endpoint.token.cmp(&b.endpoint.token))
        });
    }
    owners.iter().take_while(move |e| {
        let needed = excess != 0;
        excess = excess.saturating_sub(e.bytes);
        needed
    })
}

fn entries(directory: &Path) -> Result<Vec<Entry>> {
    let mut active = Vec::new();
    for item in fs::read_dir(directory)? {
        let path = item?.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let Some(token) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()))
        else {
            continue;
        };
        let file = match crate::regular_file::with_options(
            &path.with_extension("lease"),
            OpenOptions::new().read(true).write(true),
        ) {
            Ok((file, _)) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                cleanup(&path);
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        match file.try_lock() {
            Ok(()) => {
                cleanup(&path);
                continue;
            }
            Err(fs::TryLockError::WouldBlock) => {}
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        if let Ok(data) = crate::regular_file::read_bounded(&path, 256 * 1024)
            && let Ok(entry) = serde_json::from_slice::<Entry>(&data)
            && entry.endpoint.token == token
        {
            active.push(entry);
        }
    }
    Ok(active)
}

pub fn stop_daemons(all: bool) -> Result<()> {
    let directory = registry()?;
    let current = if all {
        None
    } else {
        Some(root(&std::env::current_dir()?.canonicalize()?))
    };
    let active = entries(&directory)?;
    let mut failure = None;
    for entry in active {
        if current.is_some() && current != entry.project {
            continue;
        }
        let path = directory
            .join(&entry.endpoint.token)
            .with_extension("lease");
        let Ok((lease, _)) =
            crate::regular_file::with_options(&path, OpenOptions::new().read(true).write(true))
        else {
            continue;
        };
        let result = (|| -> Result<()> {
            if lease.try_lock().is_ok() {
                return Ok(());
            }
            let (mut stream, _) = connect(&entry.endpoint, "")?;
            stream.set_read_timeout(Some(ELECTION_TIMEOUT))?;
            write_frame(
                &mut stream,
                &Request::Stop {
                    project: current.clone(),
                },
            )?;
            match read_frame(&mut stream)? {
                Reply::Done(None) => lock_until(&lease, Instant::now() + ELECTION_TIMEOUT)?,
                Reply::LocalDriver => {} // shared cache now hosts another project
                _ => anyhow::bail!("owner did not confirm retirement"),
            }
            Ok(())
        })();
        if let Err(error) = result
            && lease.try_lock().is_err()
            && path.exists()
        {
            failure = Some(error);
        }
    }
    if let Some(error) = failure {
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_lifetime_and_aggregate_defaults_and_overrides() {
        assert_eq!(limits(None, None), (Duration::from_secs(1800), 1024 * MIB));
        assert_eq!(
            limits(Some(7), Some(83)),
            (Duration::from_secs(7), 83 * MIB)
        );
        assert_eq!(limits(Some(0), Some(0)), (Duration::ZERO, 0));
        assert_eq!(limits(None, Some(u64::MAX)).1, 1024 * MIB);
        assert!(memory::resident().is_some_and(|rss| rss > 0));
    }

    #[cfg(unix)]
    #[test]
    fn owner_registry_rejects_substituted_entries_and_recovers() {
        let directory =
            std::env::temp_dir().join(format!("willow-entry-recovery-{}", std::process::id()));
        private_directory(&directory).unwrap();
        let member = Registration::join_at(&sample(1, false, 150).endpoint, &directory).unwrap();
        let name = member.path.with_extension("json");
        let saved = member.path.with_extension("saved");
        fs::rename(&name, &saved).unwrap();
        std::os::unix::fs::symlink(&saved, &name).unwrap();
        assert!(entries(&directory).unwrap().is_empty());
        fs::rename(&saved, &name).unwrap();
        assert_eq!(entries(&directory).unwrap().len(), 1);
        drop(member);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn owner_eviction_observes_leases_and_rejects_stale_generations() {
        let directory = std::env::temp_dir().join(format!("willow-budget-{}", std::process::id()));
        private_directory(&directory).unwrap();
        let join = |used| {
            let entry = sample(used, false, 150);
            let mut member = Registration::join_at(&entry.endpoint, &directory).unwrap();
            member.entry = entry;
            member.publish().unwrap();
            member
        };
        let mut oldest = join(1);
        let latest = join(2);
        let tick = TICK.as_nanos() as u64;
        assert!(!latest.poll(tick, || Some(0)).unwrap());
        assert!(oldest.path.with_extension("evict").exists());
        oldest.begin(None).unwrap();
        assert!(!oldest.poll(tick, || unreachable!()).unwrap());
        assert!(latest.poll(2 * tick, || Some(0)).unwrap());
        drop(latest);
        oldest.entry.busy = false;
        oldest.publish().unwrap();
        assert!(!oldest.poll(3 * tick, || Some(0)).unwrap());
        assert!(oldest.poll(4 * tick, || Some(1)).unwrap());
        drop(oldest);
        assert!(entries(&directory).unwrap().is_empty());
        fs::remove_dir_all(directory).unwrap();
    }

    fn sample(used: u64, busy: bool, budget: u64) -> Entry {
        Entry {
            endpoint: Endpoint {
                address: "127.0.0.1:1".parse().unwrap(),
                token: format!("{used:064x}"),
                pid: 0,
            },
            project: Some(PathBuf::from(format!("project-{used}"))),
            bytes: 100 * MIB,
            budget: budget * MIB,
            used,
            generation: 1,
            busy,
        }
    }

    #[test]
    fn owner_pressure_and_aggregate_budget_evict_oldest_idle_only() {
        let select = |budget, pressure| {
            let mut owners = vec![
                sample(4, false, 1024),
                sample(1, true, budget),
                sample(3, false, 1024),
                sample(2, false, 1024),
            ];
            victims(&mut owners, pressure)
                .map(|e| e.used)
                .collect::<Vec<_>>()
        };
        assert!(select(400, 0).is_empty());
        assert_eq!(select(399, 0), [2]);
        assert_eq!(select(200, 0), [2, 3]);
        assert_eq!(select(1024, 1), [2]);
        assert_eq!(select(399, 101 * MIB), [2, 3]);
        assert_eq!(select(0, u64::MAX), [2, 3, 4]);
    }
}
