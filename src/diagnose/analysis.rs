use super::{
    store::{self, Case, Evidence, Material, Scan, Store},
    Kind,
};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::{BufRead, BufReader, Read},
};

const FILE_SCAN: u64 = 64 * 1024 * 1024;
const TOTAL_SCAN: u64 = 512 * 1024 * 1024;
const LINE_LIMIT: usize = 64 * 1024;
const MAX_EVIDENCE: usize = 10_000;

/// Bounded even for a binary file or a multi-gigabyte line. Each fragment is
/// consumed, but only the first LINE_LIMIT bytes of the logical line are kept.
fn line(reader: &mut impl BufRead) -> std::io::Result<Option<(Vec<u8>, usize, bool)>> {
    let (mut result, mut bytes, mut ended) = (Vec::new(), 0, false);
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            break;
        }
        let count = buffer
            .iter()
            .position(|c| *c == b'\n')
            .map_or(buffer.len(), |i| {
                ended = true;
                i + 1
            });
        let keep = count.min(LINE_LIMIT.saturating_sub(result.len()));
        result.extend_from_slice(&buffer[..keep]);
        bytes += count;
        reader.consume(count);
        if ended {
            break;
        }
    }
    Ok((bytes > 0).then_some((result, bytes, ended)))
}
fn excerpt(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() || *c == '\t')
        .take(600)
        .collect()
}
fn category(s: &str) -> Option<&'static str> {
    let s = s.to_lowercase();
    if s.contains("out of memory") || s.contains("cuda oom") {
        Some("memory_error")
    } else if s.contains("traceback")
        || s.contains("fatal")
        || s.contains("segmentation fault")
        || s.contains("exception")
    {
        Some("process_error")
    } else if s.contains("timeout") || s.contains("timed out") || s.contains("watchdog") {
        Some("timeout")
    } else if s.contains("nccl")
        || s.contains("all_reduce")
        || s.contains("allreduce")
        || s.contains("barrier")
    {
        Some("communication_observation")
    } else if s.contains("dataloader")
        || s.contains("read(")
        || s.contains("futex")
        || s.contains("poll(")
    {
        Some("wait_observation")
    } else if s.contains("error") || s.contains("failed") {
        Some("error")
    } else if s.contains("step=") || s.contains("step ") || s.contains("iteration ") {
        Some("progress_observation")
    } else {
        None
    }
}
fn frame(s: &str) -> bool {
    let s = s.trim();
    s.starts_with('#') && s.chars().nth(1).is_some_and(|c| c.is_ascii_digit())
        || s.starts_with("File \"")
        || s.starts_with("at ")
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct FlameFunction {
    pub function: String,
    pub source: String,
    pub stuck_ranges: Vec<(u32, u32)>,
    pub leak_ranges: Vec<(u32, u32)>,
    pub evidence_id: String,
}
fn ranges(input: &str) -> Result<Vec<(u32,u32)>> {
    if input.is_empty() { return Ok(vec![]); }
    let mut out = Vec::new();
    for part in input.split([',', '/']) {
        let (a,b) = match part.split_once('-') {
            Some((a,b)) => (a.parse::<u32>()?,b.parse::<u32>()?),
            None => { let n=part.parse::<u32>()?; (n,n) }
        };
        if a>b { bail!("rank 区间起点大于终点"); }
        out.push((a,b));
    }
    Ok(out)
}
fn format_ranges(ranges: &[(u32,u32)]) -> String {
    ranges.iter().map(|(a,b)| if a==b {a.to_string()} else {format!("{a}-{b}")}).collect::<Vec<_>>().join(",")
}
fn parse_flame_label(label: &str) -> Result<Option<FlameFunction>> {
    let label = label.trim();
    let Some((symbol,ranks)) = label.rsplit_once('@') else { return Ok(None) };
    let Some((stuck,leak)) = ranks.split_once('|') else { return Ok(None) };
    let split = symbol.split_once('@').or_else(|| {
        let close=symbol.rfind(')')?;
        let open=symbol[..close].rfind('(')?;
        Some((&symbol[..open], &symbol[open+1..close]))
    });
    let Some((function,source)) = split else { return Ok(None) };
    let source = source.trim();
    let function = function.trim();
    if function.is_empty() || source.is_empty() { return Ok(None); }
    Ok(Some(FlameFunction {function:function.into(), source:source.into(), stuck_ranges:ranges(stuck)?, leak_ranges:ranges(leak)?, evidence_id:String::new()}))
}

fn parse_flamegraph(bytes: &[u8], material: &str) -> Result<Vec<FlameFunction>> {
    let xml = std::str::from_utf8(bytes).context("火焰图 SVG 不是 UTF-8")?;
    if xml.len() > 64*1024*1024 { bail!("火焰图 SVG 超过64 MiB解析上限"); }
    let mut output=Vec::new();
    static TITLE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(||regex::Regex::new(r"(?s)<title>(.*?)</title>").unwrap());
    for cap in TITLE.captures_iter(xml) {
        let decoded=cap[1].replace("&lt;","<").replace("&gt;",">").replace("&quot;", "\"").replace("&apos;","'").replace("&amp;","&");
        let stripped=regex::Regex::new(r"\s+\([^()]*samples?,[^()]*\)\s*$").unwrap().replace(&decoded,"").to_string();
        if let Some(mut f)=parse_flame_label(&stripped)? {
            f.evidence_id=format!("e-{}",&store::digest(format!("{material}:flame:{}",stripped).as_bytes())[..24]);
            output.push(f);
            if output.len()>200_000 {bail!("火焰图函数数超过200000");}
        }
    }
    Ok(output)
}
pub fn evidence(material: &str, line: usize, category: &str, text: &str) -> Evidence {
    static TIMESTAMP: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:[.,]\d+)?(?:Z|[+-]\d{2}:?\d{2})?",
        )
        .unwrap()
    });
    let id = format!(
        "e-{}",
        &store::digest(format!("{material}:{line}:{category}:{text}").as_bytes())[..24]
    );
    Evidence {
        id,
        material: material.into(),
        line,
        category: category.into(),
        text: excerpt(text),
        timestamp_text: TIMESTAMP.find(text).map(|m| m.as_str().into()),
    }
}

fn scan(store: &Store, material: &Material, budget: u64) -> Result<(Scan, Vec<Evidence>)> {
    let path = store.blob(material)?;
    let file = store::open_file(&path)?;
    if file.metadata()?.len() != material.bytes {
        bail!("材料快照长度变化，请重新导入");
    }
    let limit = FILE_SCAN.min(budget);
    let mut reader = BufReader::new(file.take(limit));
    let mut result = Scan {
        material: material.id.clone(),
        ..Scan::default()
    };
    let (mut found, mut frames, mut hash, mut hash_complete) =
        (Vec::new(), Vec::new(), Sha256::new(), true);
    static ADDRESS: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"0x[0-9a-fA-F]+").unwrap());
    while let Some((bytes, consumed, ended)) = line(&mut reader)? {
        result.bytes += consumed as u64;
        result.lines += 1;
        if consumed > bytes.len() {
            hash_complete = false;
        }
        hash.update(&bytes);
        if result.bytes == limit && result.bytes < material.bytes && !ended {
            break;
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            result.error = Some("包含非 UTF-8 数据；未解析该行".into());
            continue;
        };
        if text.contains('\0') {
            result.error = Some("包含二进制内容；请提供文本或专用适配器".into());
            continue;
        }
        if consumed > LINE_LIMIT {
            result.error = Some("超长行仅检查前 64 KiB，完整性未验证".into());
        }
        let kind = category(text)
            .or_else(|| (material.kind == Kind::Stack && frame(text)).then_some("stack_frame"));
        if let Some(kind) = kind {
            retain_observation(&mut found, evidence(&material.id, result.lines, kind, text));
        }
        if material.kind == Kind::Stack && frame(text) && frames.len() < 4096 {
            frames.push(ADDRESS.replace_all(text.trim(), "<address>").into_owned());
        }
    }
    result.complete = result.bytes == material.bytes && result.error.is_none();
    if result.bytes == material.bytes
        && hash_complete
        && format!("{:x}", hash.finalize()) != material.sha256
    {
        bail!("材料 SHA-256 不匹配，请重新导入");
    }
    if result.bytes < material.bytes {
        result.error = Some("扫描预算耗尽；后续内容未知，不能解释为无异常".into());
    }
    if result.complete && !frames.is_empty() && frames.len() < 4096 {
        result.stack_signature = Some(store::digest(frames.join("\n").as_bytes()));
    }
    Ok((result, found))
}

fn retain_observation(found: &mut Vec<Evidence>, item: Evidence) {
    // Keep two initial and two latest examples per category. Normal progress or
    // communication chatter must not crowd out a late fatal/timeout observation.
    let indices: Vec<_> = found
        .iter()
        .enumerate()
        .filter(|(_, e)| e.category == item.category)
        .map(|(i, _)| i)
        .collect();
    if indices.len() >= 4 {
        found.remove(indices[2]);
    }
    found.push(item);
}

pub fn analyze(store: &mut Store) -> Result<()> {
    let (mut scans, mut budget) = (Vec::new(), TOTAL_SCAN);
    let mut samples = BTreeMap::<String, (Vec<Evidence>, VecDeque<Evidence>)>::new();
    let mut flamegraphs=Vec::new();
    let mut flame_evidence=Vec::new();
    for material in &store.case.materials {
        if material.kind == Kind::Flamegraph {
            let parsed = (|| -> Result<Vec<FlameFunction>> {
                let blob=store.blob(material)?;
                let bytes=store::read_small(&blob, 64*1024*1024)?;
                if store::digest(&bytes)!=material.sha256 {bail!("火焰图 SHA-256 不匹配");}
                parse_flamegraph(&bytes,&material.id)
            })();
            match parsed {
                Ok(functions)=> {
                    let mut scan=Scan {material:material.id.clone(),bytes:material.bytes,complete:true,flamegraph_functions:functions.len(),..Scan::default()};
                    scan.lines=functions.len();
                    for f in &functions { if flame_evidence.len()<MAX_EVIDENCE { flame_evidence.push(Evidence {id:f.evidence_id.clone(),material:material.id.clone(),line:0,category:"flamegraph_rank_coverage".into(),text:format!("{} @ {} stuck={} leak={}",f.function,f.source,format_ranges(&f.stuck_ranges),format_ranges(&f.leak_ranges)),timestamp_text:None}); } }
                    flamegraphs.extend(functions);
                    scans.push(scan);
                    continue;
                }
                Err(error)=> { scans.push(Scan {material:material.id.clone(),error:Some(format!("{error:#}")),..Scan::default()});continue; }
            }
        }
        if material.kind == Kind::Image {
            scans.push(Scan {
                material: material.id.clone(),
                error: Some("图像仅登记，尚未进行视觉分析；需原始堆栈或文本报告".into()),
                ..Scan::default()
            });
            continue;
        }
        let allocation = FILE_SCAN.min(budget).min(material.bytes);
        // Charge even failed integrity checks: they may already have read all bytes.
        budget = budget.saturating_sub(allocation);
        match scan(store, material, allocation) {
            Ok((result, found)) => {
                for item in found {
                    let (first, recent) = samples.entry(item.category.clone()).or_default();
                    if first.len() < MAX_EVIDENCE / 16 {
                        first.push(item);
                    } else {
                        if recent.len() == MAX_EVIDENCE / 16 {
                            recent.pop_front();
                        }
                        recent.push_back(item);
                    }
                }
                scans.push(result);
            }
            Err(error) => scans.push(Scan {
                material: material.id.clone(),
                error: Some(format!("{error:#}")),
                ..Scan::default()
            }),
        }
    }
    store.case.scans = scans;
    store.case.evidence.clear();
    store.case.flamegraphs=flamegraphs;
    store.case.evidence.extend(flame_evidence);
    for category in [
        "process_error",
        "memory_error",
        "timeout",
        "error",
        "wait_observation",
        "communication_observation",
        "stack_frame",
        "progress_observation",
    ] {
        if let Some((first, recent)) = samples.remove(category) {
            store.case.evidence.extend(first);
            store.case.evidence.extend(recent);
        }
    }
    // A reanalysis never silently preserves a prior model verdict as current.
    if !store.case.hypotheses.is_empty() {
        store.case.superseded_hypotheses = std::mem::take(&mut store.case.hypotheses);
    }
    store.case.next_checks = defaults(&store.case);
    store.case.last_error = None;
    store.case.status = "analyzed_unconfirmed".into();
    store.save()
}

fn defaults(case: &Case) -> Vec<String> {
    let mut checks = vec![
        "提供同一训练运行、同一采集窗口的异常 rank 与正常对照 rank 堆栈，以及停滞前后的日志。"
            .into(),
        "核对首发异常前后的各 rank 进度及通信调用；不要将通信等待直接当作网络根因。".into(),
    ];
    if case.materials.iter().any(|m| m.rank.is_none()) {
        checks
            .push("补齐材料到 rank/host 的映射；当前未知 rank 的材料不能用于 rank 覆盖率。".into());
    }
    if case.materials.iter().any(|m| m.captured_at.is_none()) {
        checks.push(
            "补齐采集时间、时区与节点时钟偏差信息；当前文本时间戳不能直接形成跨节点因果顺序。"
                .into(),
        );
    }
    if !case.materials.iter().any(|m| m.kind == Kind::Topology) {
        checks.push("导入该运行的 rank/host/通信组拓扑快照，验证受影响范围。".into());
    }
    checks
}

pub fn read_evidence(store: &Store, id: &str, start: usize, lines: usize) -> Result<Value> {
    if start == 0 || lines == 0 || lines > 80 {
        bail!("start >= 1，lines 范围为 1..80");
    }
    let material = store.material(id)?;
    if material.kind == Kind::Image {
        bail!("图像材料不能作为文本读取");
    }
    let file = store::open_file(&store.blob(material)?)?;
    if file.metadata()?.len() != material.bytes {
        bail!("材料快照长度发生变化");
    }
    let mut reader = BufReader::new(file.take(FILE_SCAN));
    let (mut result, mut number, mut bytes, mut output_size) = (Vec::new(), 0, 0, 0);
    while let Some((data, consumed, _)) = line(&mut reader)? {
        bytes += consumed as u64;
        number += 1;
        if number < start {
            continue;
        }
        let text = std::str::from_utf8(&data).context("非 UTF-8 材料，需专用适配器")?;
        if text.contains('\0') {
            bail!("二进制材料不能作为文本读取");
        }
        let text = excerpt(text);
        output_size += text.len();
        result.push(evidence(id, number, "excerpt", &text));
        if result.len() == lines || output_size > 16 * 1024 {
            break;
        }
    }
    Ok(
        json!({"material":id,"sha256":material.sha256,"start":start,"lines":result,"scanned_bytes":bytes,
        "limited":result.len()<lines || bytes>=FILE_SCAN,"note":"每行最多600字符；快照摘要来自导入，读取本身不重新验证全文件摘要"}),
    )
}

pub fn summary(case: &Case) -> Value {
    let ranks: BTreeSet<_> = case.materials.iter().filter_map(|m| m.rank).collect();
    let analyzed: BTreeSet<_> = case
        .scans
        .iter()
        .filter(|s| s.complete)
        .map(|s| s.material.as_str())
        .collect();
    let analyzed_ranks: BTreeSet<_> = case
        .materials
        .iter()
        .filter(|m| analyzed.contains(m.id.as_str()))
        .filter_map(|m| m.rank)
        .collect();
    let mut categories = BTreeMap::<&str, usize>::new();
    for e in &case.evidence {
        *categories.entry(&e.category).or_default() += 1;
    }
    let materials: BTreeMap<_, _> = case.materials.iter().map(|m| (m.id.as_str(), m)).collect();
    let mut clusters = BTreeMap::<String, Vec<&str>>::new();
    for scan in &case.scans {
        if let Some(sig) = &scan.stack_signature {
            if let Some(m) = materials.get(scan.material.as_str()) {
                if m.captured_at.is_none() || m.group.is_none() {
                    continue;
                }
                // Never combine different capture batches/times/groups as a single snapshot.
                let key = serde_json::to_string(&(&m.batch, &m.captured_at, &m.group, sig))
                    .unwrap_or_default();
                clusters.entry(key).or_default().push(&m.id);
            }
        }
    }
    let clusters: Vec<_> = clusters.iter().take(64).map(|(key, ids)| json!({"key":key,"count":ids.len(),"sample_materials":ids.iter().take(8).collect::<Vec<_>>()})).collect();
    let mut groups=BTreeMap::<(String,String),(Vec<(u32,u32)>,Vec<(u32,u32)>,Vec<String>)>::new();
    for f in &case.flamegraphs { let g=groups.entry((f.function.clone(),f.source.clone())).or_default();g.0.extend(&f.stuck_ranges);g.1.extend(&f.leak_ranges);if g.2.len()<8{g.2.push(f.evidence_id.clone());} }
    let diffs:Vec<_>=groups.into_iter().map(|((function,source),(stuck,leak,evidence))|{let (sc,sr)=range_summary(stuck);let(lc,lr)=range_summary(leak);json!({"function":function,"source":source,"stuck_rank_count":sc,"stuck_ranges":sr,"leak_rank_count":lc,"leak_ranges":lr,"evidence":evidence})}).take(64).collect();
    json!({"id":case.id,"job":case.job,"run":case.run,"symptom":case.symptom,"window":case.window,"status":case.status,
        "materials":case.materials.len(),"expected_ranks":case.expected_ranks,"identified_ranks":ranks.len(),"fully_scanned_ranks":analyzed_ranks.len(),
        "unknown_rank_materials":case.materials.iter().filter(|m|m.rank.is_none()).count(),
        "fully_scanned_materials":analyzed.len(),"scanned_bytes":case.scans.iter().map(|s|s.bytes).sum::<u64>(),
        "evidence_retained":case.evidence.len(),"evidence_limit":MAX_EVIDENCE,"per_material_evidence_limit":32,
        "categories_retained":categories,"stack_file_clusters":clusters,"cluster_limit":64,"flamegraph_functions":case.flamegraphs.len(),"flamegraph_rank_differences":diffs,
        "caveats":["覆盖率表示材料覆盖，不表示所有线程、时间或通信组已被验证", "堆栈聚类比较整个文件的帧序列，只归一化地址；相同堆栈不证明相同根因", "日志保留原始时间文本；未对齐时区/时钟，不推断全局最早事件"]})
}
fn range_summary(mut ranges:Vec<(u32,u32)>)->(u64,String){ranges.sort_unstable();let mut merged=Vec::<(u32,u32)>::new();for(a,b)in ranges{if let Some(last)=merged.last_mut(){if a as u64<=last.1 as u64+1{last.1=last.1.max(b);continue;}}merged.push((a,b));}let count=merged.iter().map(|(a,b)|*b as u64-*a as u64+1).sum();let text=merged.iter().take(16).map(|(a,b)|if a==b{a.to_string()}else{format!("{a}-{b}")}).collect::<Vec<_>>().join(",");(count,text)}

fn safe(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .collect::<String>()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('`', "\\`")
        .replace('[', "\\[")
        .replace(']', "\\]")
}
pub fn markdown(case: &Case) -> String {
    let info = summary(case);
    let material_map: BTreeMap<_, _> = case.materials.iter().map(|m| (m.id.as_str(), m)).collect();
    let mut out = format!("# 训练 Hang 诊断：{}\n\n作业：{}；运行：{}；案件版本：{}；状态：{}。\n\n## 现象与覆盖\n\n{}\n\n时间窗口：{}\n\n材料 {} 份，完整扫描 {} 份；已标识 rank {}，完整扫描材料涉及 rank {}，预期 rank {}。未知 rank 的材料 {} 份。覆盖仅表示材料范围，不证明全部进程已检查。\n\n",
        safe(&case.id), safe(&case.job), safe(&case.run), case.revision, safe(&case.status), safe(&case.symptom), safe(case.window.as_deref().unwrap_or("未知")), case.materials.len(), info["fully_scanned_materials"], info["identified_ranks"], info["fully_scanned_ranks"], case.expected_ranks.map_or("未知".into(), |n| n.to_string()), info["unknown_rank_materials"]);
    out.push_str("## 已观察事实与证据\n\n下列为关键词或堆栈帧观察，不直接代表根因；时间文本未跨节点校准。报告最多展示 100 条，完整索引见 case.json（最多 10000 条，每材料最多 32 条）。\n\n");
    for e in case.evidence.iter().take(100) {
        let rank = material_map
            .get(e.material.as_str())
            .and_then(|m| m.rank)
            .map_or("未知".into(), |r| r.to_string());
        out.push_str(&format!(
            "- {} — {}:{}，rank={} [{}] {}\n",
            e.id,
            e.material,
            e.line,
            rank,
            safe(&e.category),
            safe(&e.text)
        ));
    }
    if case.evidence.is_empty() {
        out.push_str("未提取到可展示的观察；不代表训练没有异常。\n");
    }
    out.push_str("\n### 堆栈文件对比\n\n只在相同批次、采集时间和显式通信组内比较帧序列；组内相似不能证明根因相同。\n\n");
    if let Some(clusters) = info["stack_file_clusters"].as_array() {
        for cluster in clusters.iter().take(20) {
            out.push_str(&format!(
                "- 同帧序列材料 {} 份；样本：{}\n",
                cluster["count"],
                safe(&cluster["sample_materials"].to_string())
            ));
        }
    }
    out.push_str("\n## 候选原因（按优先级，均待验证）\n\n");
    if case.hypotheses.is_empty() {
        out.push_str("暂不能确定根因；尚无经过证据关联的候选结论。\n");
    }
    for (i, h) in case.hypotheses.iter().enumerate() {
        out.push_str(&format!(
            "{}. {}\n\n   支持证据：{}；反对证据：{}。\n\n   未验证：{}。下一步：{}\n\n",
            i + 1,
            safe(&h.cause),
            safe(&h.supports.join(", ")),
            if h.counters.is_empty() {
                "未提供（不等于不存在）".into()
            } else {
                safe(&h.counters.join(", "))
            },
            safe(&h.missing.join("；")),
            safe(&h.next_check)
        ));
    }
    out.push_str("## 受影响范围与补采建议\n\n受影响范围仅限证据所对应的材料及显式 rank；不从文件名或堆栈相似性推断整个集群受影响。处理前先完成以下验证：\n\n");
    for check in &case.next_checks {
        out.push_str(&format!("- {}\n", safe(check)));
    }
    out.push_str("\n## 不完整信息与工具状态\n\n");
    for scan in case.scans.iter().filter(|s| !s.complete).take(100) {
        out.push_str(&format!(
            "- {}：{}\n",
            scan.material,
            safe(scan.error.as_deref().unwrap_or("扫描不完整"))
        ));
    }
    for run in case.tool_runs.iter().rev().take(20) {
        out.push_str(&format!(
            "- {}：{}；{}\n",
            safe(&run.name),
            safe(&run.status),
            safe(&run.detail)
        ));
    }
    if let Some(error) = &case.last_error {
        out.push_str(&format!("\n诊断未完成：{}\n", safe(error)));
    }
    out.push_str("\n使用 `R diagnose evidence <case> <material> --start <line>` 查阅原始片段；材料位置和 SHA-256 见案件 JSON。历史版本保留在 history/。\n");
    out
}
