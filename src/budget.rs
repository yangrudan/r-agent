use anyhow::{bail, Result};
use std::{collections::BTreeMap, sync::{Mutex, OnceLock}};
#[derive(Default)]
pub struct Budget { deadline: OnceLock<tokio::time::Instant>, usage: Mutex<BTreeMap<(u64,u64),Option<u64>>> }
impl Budget {
 pub fn deadline(&self, seconds:u64)->tokio::time::Instant { *self.deadline.get_or_init(||tokio::time::Instant::now()+std::time::Duration::from_secs(seconds)) }
 pub fn record(&self, run:u64, step:u64, total:Option<u64>) { self.usage.lock().unwrap().insert((run,step),total); }
 pub fn check(&self, limit:Option<u64>)->Result<()> {
  if let Some(limit)=limit { let usage=self.usage.lock().unwrap();
   if usage.values().any(Option::is_none) { bail!("服务缺少 usage，无法继续核实 token 预算"); }
   if usage.values().flatten().fold(0u64,|a,b|a.saturating_add(*b))>=limit { bail!("达到任务累计 token 阈值 {limit}"); }
  } Ok(())
 }
}
#[cfg(test)] mod tests { use super::*; #[test] fn snapshots_and_missing_usage() { let b=Budget::default(); b.record(1,1,Some(4)); b.record(1,1,Some(5)); assert!(b.check(Some(6)).is_ok()); b.record(2,1,None); assert!(b.check(Some(100)).is_err()); assert!(b.check(None).is_ok()); } }
