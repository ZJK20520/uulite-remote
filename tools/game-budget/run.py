"""AB/BA paired GPU capture tests; no display pixels, keyboard or network inputs."""
from pathlib import Path
from statistics import median
import json,subprocess,sys

root=Path(__file__).resolve().parent
cases=[('local',60,65),('local_busy',60,89),('local_overload',60,98),
       ('remote60',60,0),('remote120',120,0),('remote144',144,0)]
rounds=2
duration=5
if '--extended' in sys.argv:
    cases=cases[-2:]
    duration=12
elif '--smoke' in sys.argv:
    cases=[cases[0],cases[-2]]
    rounds=1
    duration=2
rows=[]
filename='smoke' if '--smoke' in sys.argv else ('extended' if '--extended' in sys.argv else 'samples')
with (root/(filename+'.jsonl')).open('w',encoding='utf8') as output:
    for r in range(rounds):
        for case,fps,pressure in cases:
            for version in (['old','new'] if r%2==0 else ['new','old']):
                res=subprocess.run([str(root/'budget.exe'),version,str(fps),str(pressure),str(duration)],
                    capture_output=True,text=True,timeout=40,cwd=root)
                if res.returncode:
                    raise RuntimeError(res.stderr[:800])
                row=dict(json.loads(res.stdout.strip().splitlines()[-1]),case=case,round=r+1)
                rows.append(row)
                print(json.dumps(row),file=output,flush=True)
                print(f"{r+1} {case} {version}: {row['fps']:.1f} FPS cpu {row['cpu_machine_pct']:.3f}% gpuEnc {row['gpu_encode']:.2f}% p99 {row['p99_ms']:.2f}ms",flush=True)
summary={}
for name,_,_ in cases:
    summary[name]={}
    for ver in ['old','new']:
        data=[row for row in rows if row['version']==ver and row['case']==name]
        result={k:round(median(row[k] for row in data),4) for k in
                ['fps','cpu_machine_pct','cpu_core_pct','gpu_3d','gpu_encode','gpu_processing','work_p95_ms','p95_ms','p99_ms']}
        result.update(max_ms=round(max(row['max_ms'] for row in data),4),over100=sum(row['over100'] for row in data))
        summary[name][ver]=result
(root/(filename+'-summary.json')).write_text(json.dumps(summary,indent=2),encoding='utf8')
print('COMPLETE',len(rows),'trials')
