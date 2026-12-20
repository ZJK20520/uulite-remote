"""Read completed benchmark artifacts and create a local comparison."""
import json
import sys
from pathlib import Path
from statistics import median

d=Path(sys.argv[1])
data=[json.loads(line) for line in (d/'samples.jsonl').read_text(encoding='utf8').splitlines()]
cases={'local':'本机游戏，模拟 65%','local_busy':'本机游戏，模拟 89%','local_overload':'本机游戏，模拟 98%',
       'remote60':'远控 60 FPS','remote120':'远控 120 FPS','remote144':'远控 144 FPS'}
assert {(r['case'],r['version'],r['round']) for r in data}=={(c,v,i) for c in cases for v in ('old','new') for i in (1,2)}
assert len(data)==24
assert all(r['width']==1920 and r['height']==1080 and r['window']>=5 and r['gpu_encode']>0 for r in data)
lines=['# Windows 游戏资源调度对比','','同一台机器运行 H.264 硬件编码，使用 1920×1080 合成动态纹理和 16 Mbps 目标码率。每个场景各测两轮，第一轮先旧后新，第二轮先新后旧。每次预热 1.6 秒，再采样约 5 秒。表格按旧版 → 新版排列，使用两轮中位数。','',
       '| 场景 | 实际 FPS | CPU 占整机 % | GPU 视频编码引擎 % | GPU 3D 引擎 % |',
       '| --- | --- | --- | --- | --- |']
tail=['','## 编码出帧间隔','','| 场景 | P95（ms） | P99（ms） | 最慢一帧（ms） | 超 100 ms 次数 |',
      '| --- | --- | --- | --- | --- |']
for case,name in cases.items():
    a,b=[[r for r in data if r['case']==case and r['version']==v] for v in ['old','new']]
    def pair(k,places=2,fn=median):
        return ' → '.join(f'{fn(r[k] for r in rows):.{places}f}' for rows in (a,b))
    lines.append(f"| {name} | {pair('fps',1)} | {pair('cpu_machine_pct')} | {pair('gpu_encode')} | {pair('gpu_3d')} |")
    tail.append(f"| {name} | {pair('p95_ms')} | {pair('p99_ms')} | {pair('max_ms',2,max)} | {pair('over100',0,sum)} |")
lines+=tail+['','## 测试范围','',
    f"- 硬件编码后端为 {data[0]['backend']}。CPU 根据进程内核和用户时间折算，分母为 {data[0]['processors']} 个逻辑处理器。GPU 根据 Windows GPU Engine 计数器按测试进程 PID 分别取各类引擎中最忙的一个，不能相加，也不代表游戏或整机显卡占用。",
    '- 本机场景注入的是前台负载和本机操作信号，实测的是调度后测试进程的开销。远控场景持续模拟远端输入。原版采用旧的帧间等待和编码器轮询逻辑。两版都由相同编译配置生成。',
    '- 出帧间隔在编码器交付数据时记录。P95、P99 为各轮分位数的中位数，最大值取两轮中最慢一帧，停顿次数取两轮总和。',
    '- 使用真实 D3D11 视频处理和硬件编码，未捕获屏幕，也没有运行真实游戏。未覆盖网络、客户端解码、显示以及手柄到画面的端到端延迟。驱动、GPU 时钟及后台任务会造成波动。']
(d/'游戏预算对比.md').write_text('\n'.join(lines)+'\n',encoding='utf8')
print('\n'.join(lines[6:12]+lines[17:23]))
