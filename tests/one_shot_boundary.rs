use opendal::{Buffer,Capability,Operator,OperatorBuilder,Result,Scheme,ErrorKind};
use opendal::raw::{Access,AccessorInfo,OpWrite,RpWrite,OpStat,RpStat,oio};
use std::sync::{Arc,Mutex,atomic::{AtomicUsize,Ordering}};
use std::io::Write as _;
use sha2::{Digest,Sha256};
const CHUNK:usize=8*1024*1024;
#[derive(Debug,Clone)]
struct Probe(Arc<Mutex<Vec<usize>>>,Arc<AtomicUsize>,Scheme);
impl oio::OneShotWrite for Probe {
 async fn write_once(&self,bs:Buffer)->Result<()> {self.0.lock().unwrap().push(bs.len());Ok(())}
}
impl Access for Probe {
 type Reader=();type Writer=oio::OneShotWriter<Probe>;type Lister=();type BlockingReader=();type BlockingWriter=();type BlockingLister=();
 fn info(&self)->AccessorInfo {let mut i=AccessorInfo::default();i.set_scheme(self.2).set_native_capability(Capability{write:true,stat:true,..Default::default()});i}
 async fn stat(&self,_path:&str,_args:OpStat)->Result<RpStat>{Err(opendal::Error::new(ErrorKind::NotFound,"generated object absent"))}
 async fn write(&self,_path:&str,_args:OpWrite)->Result<(RpWrite,Self::Writer)>{self.1.fetch_add(1,Ordering::SeqCst);Ok((RpWrite::default(),oio::OneShotWriter::new(self.clone())))}
}
async fn exercise(op:&Operator,size:usize)->(&'static str,Option<ErrorKind>){
 let mut w=op.writer_with("generated-object").chunk(CHUNK).await.unwrap();
 let mut remaining=size;while remaining>0 {let n=remaining.min(CHUNK);if let Err(e)=w.write(vec![0u8;n]).await{let k=e.kind();w.abort().await.unwrap();return("write",Some(k))}remaining-=n;}
 match w.close().await {Ok(())=>("close-ok",None),Err(e)=>{let k=e.kind();w.abort().await.unwrap();("close",Some(k))}}
}
#[tokio::test]
async fn pinned_one_shot_writer_boundary() {
 for (size,want) in [(CHUNK,("close-ok",None)),(CHUNK+1,("close",Some(ErrorKind::Unsupported))),(2*CHUNK+1,("write",Some(ErrorKind::Unsupported)))] {
  let calls=Arc::new(Mutex::new(vec![]));let op=OperatorBuilder::new(Probe(calls.clone(),Arc::new(AtomicUsize::new(0)),Scheme::Custom("generated-single-write"))).finish();assert!(!op.info().full_capability().write_can_multi);
  let actual=exercise(&op,size).await;println!("{} bytes: {:?}, committed lengths {:?}",size,actual,calls.lock().unwrap());assert_eq!(actual,want);let count=calls.lock().unwrap();if size==CHUNK{assert_eq!(&*count,&[CHUNK])}else{assert!(count.is_empty())}
 }
}
#[tokio::test]
async fn memory_multichunk_control(){let op=Operator::new(opendal::services::Memory::default()).unwrap().finish();for size in [CHUNK,CHUNK+1,2*CHUNK+1]{assert_eq!(exercise(&op,size).await,("close-ok",None));assert_eq!(op.stat("generated-object").await.unwrap().content_length(),size as u64)}}

#[tokio::test]
async fn drive_large_new_object_is_rejected_before_writer() {
 let calls=Arc::new(Mutex::new(vec![]));let writers=Arc::new(AtomicUsize::new(0));
 let op=OperatorBuilder::new(Probe(calls.clone(),writers.clone(),Scheme::Gdrive)).finish();
 assert!(!op.info().full_capability().write_can_multi);
 let (tx,mut rx)=tokio::sync::mpsc::channel(32);let mut agent=lfs_dal::Agent::new(op,tx);
 let mut f=tempfile::NamedTempFile::new().unwrap();let data=vec![9u8;CHUNK+1];f.write_all(&data).unwrap();let oid=format!("{:x}",Sha256::digest(&data));
 agent.process(&serde_json::json!({"event":"upload","oid":oid,"size":data.len(),"path":f.path()}).to_string()).await.unwrap();
 let result:serde_json::Value=serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
 assert_eq!(result["event"],"complete");assert_eq!(result["error"]["message"],"Google Drive backend does not support new uploads larger than 8 MiB");
 agent.process(r#"{"event":"terminate"}"#).await.unwrap();assert_eq!(writers.load(Ordering::SeqCst),0);assert!(calls.lock().unwrap().is_empty());
}
