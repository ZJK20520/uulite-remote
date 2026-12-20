"""Build an isolated Windows benchmark from the workspace's actual MF/NV12 path.
Usage: python tools/game-budget/build.py <new ASCII scratch directory>
Requires the same cargo and linker environment as cargo test --workspace.
No executable or file in the live app/install is modified.
"""
import json
from pathlib import Path
import shutil
import subprocess
import sys

here = Path(__file__).resolve().parent
root = next(p for p in here.parents if (p/'crates/app/src/game_budget.rs').is_file())
work = Path(sys.argv[1]).resolve()
work.mkdir(exist_ok=True, parents=True)
run = work / 'run'
run.mkdir(exist_ok=True)
if not str(work).isascii() or work.is_relative_to(root):
    raise SystemExit('Choose an ASCII scratch directory outside the repository')
with (work/'deps.jsonl').open('wb') as f:
    subprocess.run(['cargo','test','--workspace','--offline','--locked','--no-run','--message-format=json'],
                       cwd=root, stdout=f, check=True)
src = work / 'source'
shutil.copytree(root/'crates/media/src', src, dirs_exist_ok=True)
mods = (src/'lib.rs').read_text(encoding='utf8')
(src/'main.rs').write_text(mods + '\nmod game_budget;\n' + (here/'measure.rs').read_text(encoding='utf8'), encoding='utf8')
p = src/'gpu_pipeline.rs'
s = p.read_text(encoding='utf8')
def replace(a,b):
    global s
    assert s.count(a)==1, a
    s=s.replace(a,b)
def splice(a,b,text):
    global s
    i=s.index(a)
    j=s.index(b,i)
    s=s[:i]+text+s[j:]

# Only replace the desktop source; use the real hardware video processor, MF
# encoder, packet queue, frame timestamps and pacing. No AcquireNextFrame.
splice('                let width = ((odesc.', '                let is_cross_gpu', '''
                let (width, height) = (1920u32,1080u32);
''')
replace('        dupl: Option<IDXGIOutputDuplication>,','''        dupl: Option<IDXGIOutputDuplication>,
        patterns: Vec<ID3D11Texture2D>,''')
replace('                let dupl = duplicate_output_compat(&output1, &cap_device)?;', '''
                // Deterministic moving background and foreground rectangle in VRAM.
                let mut patterns = Vec::new();
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width, Height: height, MipLevels: 1, ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {Count:1,Quality:0},
                    Usage: D3D11_USAGE_DEFAULT, BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                    ..Default::default()
                };
                for k in 0..12u32 {
                    let mut pixels = vec![0u32; (width*height) as usize];
                    for (i, pix) in pixels.iter_mut().enumerate() {
                        let x = i as u32 % width;
                        let y = i as u32 / width;
                        let z = x + k*4;
                        *pix = if x.abs_diff(600+k*23)<128 && y.abs_diff(520)<156 {0xff78bfff}
                        else {0xff000000 | ((z^y)&255)<<16 | ((z/8 + y/4)&255)<<8 | ((z*y/12)&127)};
                    }
                    let init = windows::Win32::Graphics::Direct3D11::D3D11_SUBRESOURCE_DATA {
                        pSysMem: pixels.as_ptr().cast(), SysMemPitch: width*4, SysMemSlicePitch:0,
                    };
                    let mut tex = None;
                    cap_device.CreateTexture2D(&desc, Some(&init), Some(&mut tex))?;
                    patterns.push(tex.unwrap());
                }
''')
replace('                    dupl: Some(dupl),','                    dupl: None, patterns,')
splice('                let t_acq = Instant::now();','                let (slot_idx, copy_us)', '''
                let reuse_static_slot:Option<usize>=None;
                let acq_us=1u64;
''')
splice('                    // Microsoft DXGI ALWAYS delivers', '                    if self.pending_force_idr {', '')
splice('                        let res_obj =', '                        let mut tex_desc =', '''
                        let bgra_tex = self.patterns[self.frame_idx as usize % self.patterns.len()].clone();
''')
replace('                video_context.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);',
        '                if !crate::baseline() { video_context.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false); }')
s=s.replace('Some(&mut in_view_opt),\n                            )?;', 'Some(&mut in_view_opt),\n                            ).map_err(|e| anyhow::anyhow!("input view: {e}"))?;')
s=s.replace('blt_res?;', 'blt_res.map_err(|e| anyhow::anyhow!("VP blt: {e}"))?;')
replace('                    poll_wait: PollWait::new(),',
        '                    poll_wait: if crate::baseline() { PollWait(None) } else { PollWait::new() },')
assert 'AcquireNextFrame(' not in s
p.write_text(s,encoding='utf8')
p=src/'game_budget.rs'
s=(root/'crates/app/src/game_budget.rs').read_text(encoding='utf8')
# Deterministic injected foreground samples. Still run the actual detector,
# cap hysteresis, controller override and the per-second GPU query.
splice('                let s = if remote { Sample::default()', '                let cap = detector.sample', '''
                if !remote && gpu.is_none() { gpu = Gpu::open(); }
                if !remote { if let Some(g) = gpu.as_mut() { g.load(std::process::id()); } }
                let s = Sample {pid:100, local:!remote, exclusive:false, gpu:crate::pressure()};
''')
s=s.replace('            let mut gpu_retry = Instant::now();','')
s=s.replace('    struct Gpu {', '    pub(crate) struct Gpu {').replace('        fn open() -> Option<Self>', '        pub(crate) fn open() -> Option<Self>')
s=s.replace('mod win {','pub(crate) mod win {')
replace('        fn load(&mut self, pid: u32) -> f64 {','''        fn load(&mut self, pid:u32) -> f64 { self.engine(pid,"_engtype_3D") }
        pub(crate) fn engine(&mut self, pid: u32, engine:&str) -> f64 {''')
replace('.contains("_engtype_3D")', '.contains(engine)')
p.write_text(s,encoding='utf8')
args=['--edition=2021','-C','opt-level=3','-Awarnings','-o','run/budget.exe','source/main.rs']
for line in (work/'deps.jsonl').read_text(encoding='utf-8-sig').splitlines():
    row=json.loads(line)
    for lib in row.get('linked_paths',[]):args+=['-L',lib]
    for file in row.get('filenames',[]):
        if not file.endswith(('.rlib','.dll')):continue
        args+=['-L','dependency='+str(Path(file).parent)]
        name=row['target']['name']
        if name=='windows_sys' and not row['package_id'].endswith('@0.59.0'): continue
        if name in 'uu_proto tokio windows windows_sys tracing anyhow bincode jpeg_encoder serde serde_json lz4_flex zune_jpeg'.split() and file.endswith('.rlib'):
            args+=['--extern',name+'='+file]
(work/'bench.args').write_text('\n'.join(args)+'\n',encoding='utf8')
subprocess.run(['rustc','@bench.args'],cwd=work,check=True)
shutil.copyfile(here/'run.py',run/'run.py')
