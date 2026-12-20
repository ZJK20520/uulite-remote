use game_budget::{Activity, Governor, win::Gpu};
use gpu_pipeline::DesktopStreamPipeline;
use std::time::{Duration, Instant};
use windows_sys::Win32::{Foundation::FILETIME,System::Threading::{GetCurrentProcess,GetProcessTimes}};

#[link(name="winmm")]
extern "system" {
    fn timeBeginPeriod(period:u32)->u32;
    fn timeEndPeriod(period:u32)->u32;
}
fn baseline()->bool { std::env::args().nth(1).unwrap()=="old" }
static PRESSURE: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
fn pressure()->f64 { *PRESSURE.get().unwrap() }
fn cpu_seconds()->f64 {
    unsafe {
        let mut a:FILETIME=std::mem::zeroed();
        let mut b=a;let mut k=a;let mut u=a;
        assert_ne!(GetProcessTimes(GetCurrentProcess(),&mut a,&mut b,&mut k,&mut u),0);
        let ticks=|t:FILETIME| ((t.dwHighDateTime as u64)<<32) | t.dwLowDateTime as u64;
        (ticks(k)+ticks(u)) as f64/1e7
    }
}
fn main()->anyhow::Result<()> {
    let args:Vec<_>=std::env::args().collect();
    let old=baseline();
    let requested:u32=args[2].parse()?;
    let pressure:f64=args[3].parse()?;
    let remote=pressure==0.;
    let duration:f64=args[4].parse()?;
    PRESSURE.set(pressure).unwrap();
    unsafe {timeBeginPeriod(1);}
    let mut pipe=DesktopStreamPipeline::new_with_opts(uu_proto::VideoCodec::H264,requested,16_000_000,0,false)?;
    anyhow::ensure!(pipe.is_zero_copy_gpu(),"Hardware pipeline unavailable");
    let activity=Activity::new();
    if remote { activity.mark(); }
    let mut governor=(!old).then(|| Governor::new(activity.clone()));
    let interval=Duration::from_micros(1_000_000/requested as u64);
    let mut deadline=Instant::now();
    let mut encode=||->anyhow::Result<Option<(f64, Instant)>>{
        if remote && !old { activity.mark(); }
        let t0=Instant::now();
        let Some(packet)=pipe.capture_and_encode()? else { return Ok(None) };
        let ready=Instant::now();
        let work=(ready.duration_since(t0).as_secs_f64()*1000., ready);
        if packet.acq_us==0 && packet.enc_us==0 {return Ok(Some(work))}
        if let Some(g)=governor.as_mut(){g.pace(t0,requested)}
        else {
            deadline+=interval;
            if Instant::now()>deadline+interval { deadline=t0+interval; }
            while Instant::now()+Duration::from_millis(2)<deadline { std::thread::sleep(Duration::from_millis(1)); }
            while Instant::now()<deadline {std::thread::yield_now();}
        }
        Ok(Some(work))
    };
    let warmup=Instant::now();
    while warmup.elapsed().as_secs_f64()<1.6 {encode()?;}
    let mut gpu3d=Gpu::open().expect("GPU counters not available");
    let mut gpuenc=Gpu::open().unwrap();
    let mut gpuvp=Gpu::open().unwrap();
    let start=Instant::now();
    let c=cpu_seconds();
    let mut samples=Vec::new();
    let mut work=Vec::new();
    let mut last=start;
    while start.elapsed().as_secs_f64()<duration {
        if let Some((cost,now))=encode()? {
            if !work.is_empty() { samples.push((now-last).as_secs_f64()*1000.); }
            work.push(cost);
            last=now;
        }
    }
    let elapsed=start.elapsed().as_secs_f64();
    let cpu=(cpu_seconds()-c)*100./elapsed;
    let pid=std::process::id();
    let d3=gpu3d.engine(pid,"_engtype_3D");
    let enc=gpuenc.engine(pid,"_engtype_VideoEncode");
    let vp=gpuvp.engine(pid,"_engtype_VideoProcessing");
    unsafe {timeEndPeriod(1);}
    anyhow::ensure!(samples.len()>=8 && enc>0.,"Insufficient frames or missing process GPU counters");
    samples.sort_by(f64::total_cmp);
    work.sort_by(f64::total_cmp);
    let n=samples.len();
    let cores=std::thread::available_parallelism()?.get();
    let (width,height)=pipe.dimensions();
    println!("{}",serde_json::json!({"version":args[1],"pid":pid,"requested":requested,"pressure":pressure,
        "backend":format!("{:?}", pipe.backend()),"width":width,"height":height,"window":elapsed,"frames":work.len(),
        "fps":work.len() as f64/elapsed,"processors":cores,"cpu_core_pct":cpu,"cpu_machine_pct":cpu/cores as f64,
        "gpu_3d":d3,"gpu_encode":enc,"gpu_processing":vp,"p95_ms":samples[n*95/100],"p99_ms":samples[n*99/100],
        "work_p95_ms":work[work.len()*95/100],"max_ms":samples[n-1],"over100":samples.iter().filter(|x|**x>100.).count()}));
    Ok(())
}
