//! Read-only view of the shell snapshots T3 Connect has already synced.
//! Chromium owns the database lock. Read immutable tables and complete
//! journal records only, without opening the DB or accessing relay credentials.
use super::*;

type Records = HashMap<(String, u8), (u64, Vec<u8>)>;
const SHELL: u8 = 2;
const DETAIL: u8 = 3;
const CONFIG: u8 = 4;
const BLOB: u8 = 128;
const MAX: usize = 32 * 1024 * 1024;

fn take<'a>(input: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    let (head, tail) = input.split_at_checked(n)?;
    *input = tail;
    Some(head)
}

fn varint(input: &mut &[u8]) -> Option<usize> {
    let mut n = 0;
    for shift in (0..63).step_by(7) {
        let b = take(input, 1)?[0];
        n |= usize::from(b & 127).checked_shl(shift)?;
        if b < 128 {
            return Some(n);
        }
    }
    None
}

fn field<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    let n = varint(input)?;
    take(input, n)
}

// Chromium object-store key: database 1, store 2 or 4, data index 1,
// string key containing the environment UUID in UTF-16BE.
fn record(out: &mut Records, key: &[u8], seq: u64, value: &[u8]) {
    let [0, 1, store @ (SHELL | CONFIG | DETAIL), index @ (1 | 3), 1, len, raw @ ..] = key else {
        return;
    };
    if raw.len() != *len as usize * 2 || (*len != 36 && *len != 73) {
        return;
    }
    let id: String = raw.chunks_exact(2).map(|c| c[1] as char).collect();
    let kind = if *index == 3 { *store | BLOB } else { *store };
    let entry = out.entry((id, kind)).or_default();
    if seq >= entry.0 {
        *entry = (seq, value.to_vec());
    }
}

fn batch(mut data: &[u8], out: &mut Records) -> Option<()> {
    let seq = u64::from_le_bytes(take(&mut data, 8)?.try_into().ok()?);
    let count = u32::from_le_bytes(take(&mut data, 4)?.try_into().ok()?);
    for i in 0..count {
        let tag = take(&mut data, 1)?[0];
        let key = field(&mut data)?;
        let value = match tag {
            0 => &[][..],
            1 => field(&mut data)?,
            _ => return None,
        };
        record(out, key, seq.checked_add(i.into())?, value);
    }
    Some(())
}

fn journal(bytes: &[u8], out: &mut Records) {
    let mut pending = Vec::new();
    for mut block in bytes.chunks(32768) {
        while let Some(header) = take(&mut block, 7) {
            let len = u16::from_le_bytes([header[4], header[5]]) as usize;
            let Some(part) = take(&mut block, len) else {
                break;
            };
            match header[6] {
                1 => {
                    batch(part, out);
                }
                2 => {
                    pending.clear();
                    pending.extend_from_slice(part);
                }
                kind @ (3 | 4) if !pending.is_empty() => {
                    pending.extend_from_slice(part);
                    if kind == 4 {
                        batch(&pending, out);
                        pending.clear();
                    }
                }
                _ => break,
            }
        }
    }
}

fn decompress(input: &[u8]) -> Option<Vec<u8>> {
    if snap::raw::decompress_len(input).ok()? > MAX {
        return None;
    }
    snap::raw::Decoder::new().decompress_vec(input).ok()
}

fn block(file: &[u8], mut handle: &[u8]) -> Option<Vec<u8>> {
    let offset = varint(&mut handle)?;
    let len = varint(&mut handle)?;
    let mut data = file.get(offset..)?;
    let raw = take(&mut data, len)?;
    match data.first()? {
        0 => Some(raw.to_vec()),
        1 => decompress(raw),
        _ => None,
    }
}

fn entries(mut data: &[u8], mut visit: impl FnMut(&[u8], &[u8])) -> Option<()> {
    let tail = data.len().checked_sub(4)?;
    let restarts = u32::from_le_bytes(data[tail..].try_into().ok()?) as usize;
    data = data.get(..tail.checked_sub(restarts.checked_mul(4)?)?)?;
    let mut key = Vec::new();
    while !data.is_empty() {
        let shared = varint(&mut data)?;
        let suffix = varint(&mut data)?;
        let size = varint(&mut data)?;
        if shared > key.len() {
            return None;
        }
        key.truncate(shared);
        key.extend_from_slice(take(&mut data, suffix)?);
        visit(&key, take(&mut data, size)?);
    }
    Some(())
}

fn table(file: &[u8], out: &mut Records) -> Option<()> {
    let mut footer = file.get(file.len().checked_sub(48)?..)?;
    varint(&mut footer)?;
    varint(&mut footer)?;
    let index = block(file, footer)?;
    entries(&index, |_, handle| {
        if let Some(data) = block(file, handle) {
            entries(&data, |key, value| {
                if key.len() < 8 {
                    return;
                }
                let (key, trailer) = key.split_at(key.len() - 8);
                let tag = u64::from_le_bytes(trailer.try_into().unwrap());
                record(out, key, tag >> 8, if tag & 255 == 1 { value } else { &[] });
            });
        }
    })
}

// The IndexedDB value version precedes a Blink envelope and a V8 string.
// Some Chromium builds also apply Snappy inside the value.
fn payload<'a>(
    records: &'a Records,
    id: &str,
    store: u8,
    dir: &std::path::Path,
) -> Option<std::borrow::Cow<'a, [u8]>> {
    let mut data = records.get(&(id.to_owned(), store))?.1.as_slice();
    varint(&mut data)?;
    if !data.starts_with(&[255, 17, 1]) {
        return Some(std::borrow::Cow::Borrowed(data));
    }
    let mut meta = records
        .get(&(id.to_owned(), store | BLOB))?
        .1
        .strip_prefix(&[0])?;
    let number = varint(&mut meta)?;
    let file = dir
        .with_extension("blob")
        .join(format!("1/{:02x}/{number:x}", (number >> 8) & 255));
    if file.metadata().ok()?.len() > MAX as u64 {
        return None;
    }
    Some(std::borrow::Cow::Owned(fs::read(file).ok()?))
}

fn decode<T: serde::de::DeserializeOwned>(data: &[u8]) -> Option<T> {
    let expanded;
    let mut data = data;
    if let Some(raw) = data.strip_prefix(&[255, 17, 2]) {
        expanded = decompress(raw)?;
        data = &expanded;
    }
    let pos = data.windows(2).take(24).position(|w| w == [255, 16])?;
    data = &data[pos + 2..];
    while data.first() == Some(&0) {
        data = &data[1..];
    }
    let encoding = take(&mut data, 1)?[0];
    let raw = field(&mut data)?;
    let text = match encoding {
        b'"' => raw.iter().map(|&b| char::from(b)).collect(),
        b'c' => String::from_utf16(
            &raw.chunks_exact(2)
                .map(|p| u16::from_le_bytes([p[0], p[1]]))
                .collect::<Vec<_>>(),
        )
        .ok()?,
        _ => return None,
    };
    serde_json::from_str(&text).ok()
}

#[derive(Default)]
struct Watch {
    title: Option<String>,
    checked: Option<Instant>,
    signature: Vec<(u64, u64, SystemTime)>,
}

impl Watch {
    fn start(
        &mut self,
        local: &str,
        title: Option<&str>,
        job: &mut Option<thread::JoinHandle<Option<Vec<T3Model>>>>,
    ) -> Option<()> {
        if self.title.as_deref() != title {
            self.title = title.map(str::to_owned);
            self.checked = None;
            self.signature.clear();
        }
        if local.is_empty()
            || self
                .checked
                .is_some_and(|t| t.elapsed() < Duration::from_secs(1))
        {
            return None;
        }
        self.checked = Some(Instant::now());
        let dir = t3_local_storage_dir()?
            .parent()?
            .parent()?
            .join("IndexedDB/t3code_app_0.indexeddb.leveldb");
        let files = local_storage_files(&dir);
        let signature: Vec<_> = files.iter().map(|(n, _, len, t)| (*n, *len, *t)).collect();
        if self.signature == signature {
            return None;
        }
        self.signature = signature;
        let local = local.to_owned();
        let title = self.title.clone();
        *job = Some(thread::spawn(move || {
            let mut records = Records::new();
            for (_, path, len, _) in files {
                if len > MAX as u64 {
                    continue;
                }
                let data = fs::read(&path).ok()?;
                if path.extension()?.to_str()? == "log" {
                    journal(&data, &mut records);
                } else {
                    table(&data, &mut records)?;
                }
            }
            let mut models = HashMap::new();
            for (id, kind) in records.keys() {
                let kind = *kind;
                if id == &local || !matches!(kind, SHELL | CONFIG) {
                    continue;
                }
                let Some(mut item) =
                    payload(&records, id, kind, &dir).and_then(|raw| decode::<JsonValue>(&raw))
                else {
                    continue;
                };
                if item["environmentId"].as_str() != Some(id.as_str()) {
                    continue;
                }
                let model = models.entry(id.clone()).or_insert_with(T3Model::default);
                if kind == SHELL {
                    item["kind"] = json!("snapshot");
                    model.apply_shell_item(&item);
                } else {
                    item["type"] = json!("snapshot");
                    model.apply_config_item(&item);
                }
                model.environment_id = id.clone();
                if kind == SHELL {
                    model.window_title = title.clone();
                    if let Some(thread) = model
                        .focused_thread_id()
                        .filter(|_| title.is_some())
                        .map(str::to_owned)
                    {
                        if let Some((used, max)) = usage(&records, &dir, id, &thread) {
                            model.follow_thread(&thread);
                            model.context_used = used;
                            model.context_max = max;
                        }
                    }
                }
            }
            Some(models.into_values().collect())
        }));
        Some(())
    }
}

// Decoding the desktop cache must not delay WebSocket acknowledgements.
#[derive(Default)]
pub(super) struct Reader {
    watch: Watch,
    job: Option<thread::JoinHandle<Option<Vec<T3Model>>>>,
}

impl Reader {
    pub(super) fn poll(&mut self, local: &str, title: Option<&str>) -> Option<Vec<T3Model>> {
        if let Some(job) = &self.job {
            if !job.is_finished() {
                return None;
            }
            let result = self.job.take()?.join().ok().flatten();
            if result.is_none() {
                self.watch.signature.clear();
            }
            return result;
        }
        self.watch.start(local, title, &mut self.job);
        None
    }
}

// Ignore message history and all unrelated projection fields.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Detail {
    environment_id: String,
    thread_id: String,
    snapshot: Snapshot,
}
#[derive(serde::Deserialize)]
struct Snapshot {
    projection: Projection,
}
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Projection {
    #[serde(default)]
    provider_turns: Vec<Usage>,
    #[serde(default)]
    provider_threads: Vec<Usage>,
}
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Usage {
    token_usage: Option<JsonValue>,
    context_usage: Option<JsonValue>,
}

fn usage(records: &Records, dir: &std::path::Path, env: &str, thread: &str) -> Option<(f64, f64)> {
    let bytes = payload(records, &format!("{env}:{thread}"), DETAIL, dir)?;
    let item: Detail = decode(&bytes)?;
    if item.thread_id != thread || item.environment_id != env {
        return None;
    }
    let p = item.snapshot.projection;
    p.provider_turns
        .iter()
        .rev()
        .find_map(|v| parse_usage(v.token_usage.as_ref()?))
        .or_else(|| {
            p.provider_threads
                .iter()
                .rev()
                .find_map(|v| parse_usage(v.context_usage.as_ref()?))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_reassembles_fragments_and_ignores_incomplete_tail() {
        let mut key = vec![0, 1, SHELL, 1, 1, 36];
        key.extend("a".repeat(36).encode_utf16().flat_map(u16::to_be_bytes));
        let mut data = 42u64.to_le_bytes().to_vec();
        data.extend([1, 0, 0, 0, 1, 78]);
        data.extend(&key);
        data.extend([2, 5, 6]);
        let mut bytes = vec![0, 0, 0, 0, 32, 0, 2];
        bytes.extend(&data[..32]);
        bytes.extend([0, 0, 0, 0, (data.len() - 32) as u8, 0, 4]);
        bytes.extend(&data[32..]);
        let mut out = Records::new();
        journal(&bytes[..bytes.len() - 1], &mut out);
        assert!(out.is_empty());
        journal(&bytes, &mut out);
        record(&mut out, &key, 41, &[1]);
        assert_eq!(out[&("a".repeat(36), SHELL)], (42, vec![5, 6]));
        record(&mut out, &key, 43, &[]);
        assert!(out[&("a".repeat(36), SHELL)].1.is_empty());
    }

    #[test]
    fn decodes_compressed_unicode_snapshot() {
        let text = r#"{"title":"日本語"}"#;
        let raw: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut blink = vec![255, 21, 254, 0, 255, 16, 0, b'c', raw.len() as u8];
        blink.extend(raw);
        let mut value = vec![255, 17, 2];
        value.extend(snap::raw::Encoder::new().compress_vec(&blink).unwrap());
        assert_eq!(decode::<JsonValue>(&value).unwrap()["title"], "日本語");
        value.pop();
        assert!(decode::<JsonValue>(&value).is_none());
    }

    #[test]
    fn context_requires_matching_environment_and_thread() {
        let mut records = Records::new();
        let data = br#"{"environmentId":"env","threadId":"id","snapshot":{"projection":{"providerTurns":[{"tokenUsage":{"usedTokens":12,"maxTokens":50}}]}}}"#;
        let mut raw = vec![
            1,
            255,
            16,
            b'"',
            (data.len() as u8 & 127) | 128,
            (data.len() >> 7) as u8,
        ];
        raw.extend(data);
        for id in ["env:id", "env:other", "other:id"] {
            records.insert((id.into(), DETAIL), (1, raw.clone()));
        }
        let dir = std::path::Path::new(".");
        assert_eq!(usage(&records, dir, "env", "id"), Some((12., 50.)));
        assert_eq!(usage(&records, dir, "env", "other"), None);
        assert_eq!(usage(&records, dir, "other", "id"), None);
    }
}
