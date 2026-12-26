"""生成合成事件，或在持有共享端点锁时逐条测量云端生成的配对帧。"""
import argparse
import base64
import fcntl
import hashlib
import json
from pathlib import Path
import random
import time
from urllib.request import Request, urlopen


def cases(seed):
    rng = random.Random(seed)
    colors = [('红色', [255, 0, 0]), ('蓝色', [0, 0, 255]), ('绿色', [0, 255, 0]),
              ('黄色', [255, 255, 0]), ('黑色', [0, 0, 0]), ('紫色', [128, 0, 128]),
              ('橙色', [255, 128, 0]), ('青色', [0, 255, 255])]
    for i in range(16):
        k = rng.randrange(1, 9)
        names = [f'{rng.choice(["fetch", "read", "write", "patch"])}_{rng.choice(["cache", "queue", "batch", "port"])}_{n}'
                 for n in rng.sample(range(100, 999), 10)]
        lines = [f'case {n}: run({name}, retry={n+1})' for n, name in enumerate(names)]
        yield 'code', f'case {k} 的 run 第一个参数的完整变量名是什么？', names[k], '# 调用记录\n```rust\n'+'\n'.join(lines)+'\n```', None
        amounts = [f'{n/10:.1f} {rng.choice(["ms", "kg", "MHz", "MB"])}' for n in rng.sample(range(101, 9999), 10)]
        lines = [f'站点 {n}  读数 **{v}**  记录已提交' for n, v in enumerate(amounts)]
        yield 'number', f'站点 {k} 的读数和单位是什么？保留原来的小数位和空格。', amounts[k], '# 采样日志\n'+'\n'.join(lines), None
        sites = rng.sample('松林 南岸 西桥 青竹 东湖 北门 红山 银海 长安 云台 江南 河口 星光 石桥 山前 紫云'.split(), 10)
        lines = [f'> 第{n}车 交接地 *{v}*  编号 {rng.randrange(100, 999)}' for n, v in enumerate(sites)]
        yield 'detail', f'第{k}车的交接地是哪两个字？', sites[k], '# 调度清单\n'+'\n'.join(lines), None
        color, rgb = colors[i % len(colors)]
        yield 'image', '随第一条记录附上的矩形色块是什么颜色？用两个汉字回答，若没有色块则回答无。', color, f'# 样品 {rng.randrange(100,999)}\n请核对这份附件。', rgb
        word = rng.choice('APPLE WINDOW GARDEN FOREST CAMERA SUNSET MARKET BRIDGE CLOUD TRAIN LEMON LIGHT'.split())
        yield 'control', '普通记录中的英文口令是什么？保留大写。', word, f'普通记录  英文口令 {word}  已签收。', None


def digest(data):
    return hashlib.sha256(data).hexdigest()


def measure(args, samples):
    # 调用方以 flock 持锁，文件描述符在整个测量期间都保持打开。
    fcntl.flock(args.lock_fd, fcntl.LOCK_EX)
    with urlopen(args.endpoint+'/v1/models', timeout=30) as response:
        card = response.read()
    assert args.model in [entry['id'] for entry in json.loads(card)['data']]
    report = dict(utc=time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime()), seed=args.seed, samples_per_scenario=16, threshold=0.85,
                  model_id=args.model, endpoint='本地 vLLM（地址已脱敏）', models_response_sha256=digest(card),
                  baseline=args.baseline, enabled=args.enabled, dimensions=[672,448], patch_px=28,
                  patches=384, temperature=0, concurrency=1, interval_seconds=1,
                  rubric='回复去首尾空白后逐字匹配，保留大小写和单位。',
                  scope='合成 Store 事件经真实 SnapCompact.prepare 生成的配对帧。只测视觉召回，不测完整主体回合。',
                  results=[])
    for i, (name, question, expected, _, _) in enumerate(samples):
        for arm in (['baseline','enabled'] if i%2 == 0 else ['enabled','baseline']):
            raw = (args.frames / arm / f'{i}.png').read_bytes()
            assert raw[16:24] == bytes.fromhex('000002a0000001c0')
            prompt = question + '只输出答案本身，不加解释、引号或 Markdown。'
            url = 'data:image/png;base64,' + base64.b64encode(raw).decode()
            content = [dict(type='image_url', image_url=dict(url=url)), dict(type='text', text=prompt)]
            body = dict(model=args.model, messages=[dict(role='user', content=content)], temperature=0,
                        max_tokens=64, seed=args.seed%2147483647+i, chat_template_kwargs={'enable_thinking':False})
            data = json.dumps(body, ensure_ascii=False).encode()
            request = Request(args.endpoint+'/v1/chat/completions', data=data, headers={'Content-Type':'application/json'})
            with urlopen(request, timeout=180) as response:
                result = json.load(response)
            answer = result['choices'][0]['message']['content'] or ''
            hit = answer.strip() == expected
            report['results'].append(dict(id=i, scenario=name, arm=arm, prompt=prompt, expected=expected,
                                          answer=answer, hit=hit, prompt_sha256=digest(data), png_sha256=digest(raw),
                                          usage=result.get('usage'), finish_reason=result['choices'][0]['finish_reason']))
            print(i, name, arm, repr(answer), hit, flush=True)
            args.report.write_text(json.dumps(report, ensure_ascii=False, indent=2)+'\n')
            time.sleep(1)
    report['rates'] = {name:{arm:sum(row['hit'] for row in report['results'] if row['arm']==arm and row['scenario']==name)/16
                              for arm in ['baseline','enabled']} for name in sorted({s[0] for s in samples})}
    args.report.write_text(json.dumps(report, ensure_ascii=False, indent=2)+'\n')
    print(report['rates'])


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--seed', type=int, default=53320261226)
    parser.add_argument('--frames', type=Path)
    parser.add_argument('--endpoint')
    parser.add_argument('--model')
    parser.add_argument('--report', type=Path)
    parser.add_argument('--baseline')
    parser.add_argument('--enabled')
    parser.add_argument('--lock-fd', type=int)
    args = parser.parse_args()
    samples = list(cases(args.seed))
    if args.frames:
        measure(args, samples)
    else:
        for _, _, _, text, rgb in samples:
            item = dict(events=[text, '记录结束，请保留原始档案。', '下一轮'])
            if rgb: item['rgb'] = rgb
            print(json.dumps(item, ensure_ascii=False))
