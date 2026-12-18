#!/usr/bin/env python3
"""Independent 1440p120 evidence over real exported MP4 and Portable.

Does not import Kadrs, model tests or its generating fixture. Entire raw video
is never buffered: stock FFmpeg decodes both little coded rails, one packet at
a time. The fixture contract and audible-correlation bounds below are fixed.
"""
import argparse
import copy
from fractions import Fraction
from hashlib import file_digest, sha256
import json
from math import sqrt
from pathlib import Path, PurePosixPath
from struct import iter_unpack
from subprocess import PIPE, Popen, check_output
import wave

W, H, FPS, RATE = 2560, 1440, 120, 48000
PX = 1792
RH = 64
BARS = PX * RH * 2
PAIRS = 48000
MARKS = ((28041, 20841, 1200), (50537, 43337, 1536))
CORRELATION_MIN = 0.90
MAX_ACCEPTABLE_LAG_SAMPLES = 4
SEARCH_RADIUS = 64
PAPER_BASE = list(range(0, 36)) + list(range(60, 108)) + list(range(132, 168))
PAPER_SLIP = list(range(0, 36)) + list(range(61, 109)) + list(range(132, 168))


def digest(path):
    with path.open('rb') as f:
        return file_digest(f, 'sha256').hexdigest()


def cmd(*args):
    return check_output([str(x) for x in args])


def probe(path, stream, *args):
    return json.loads(cmd('ffprobe', '-v', 'error', '-select_streams', stream,
                          *args, '-of', 'json', path))


def frames(path, fps, n):
    d = probe(path, 'v:0', '-show_frames', '-show_streams', '-show_entries',
              'frame=pts,best_effort_timestamp,duration,pkt_duration:stream=codec_name,width,height,avg_frame_rate,r_frame_rate,time_base,start_pts,duration_ts,color_range,color_space,color_transfer,color_primaries,pix_fmt')
    s, = d['streams']
    assert (int(s['width']), int(s['height']), s['codec_name']) == (W, H, 'h264'), (path, s)
    t = Fraction(s['time_base'])
    assert Fraction(s['r_frame_rate']) == Fraction(s['avg_frame_rate']) == fps and s['start_pts'] == 0
    assert int(s['duration_ts']) * t == Fraction(n, fps), (path, s)
    assert len(d['frames']) == n
    pts = []
    for i, f in enumerate(d['frames']):
        expected = Fraction(i, fps)
        assert Fraction(f['pts']) * t == Fraction(f['best_effort_timestamp']) * t == expected, (path, i, f)
        duration = f.get('duration', f.get('pkt_duration'))
        if duration is not None:
            assert int(duration)*t == Fraction(1, fps), (path, i, f)
        pts.append(int(f['pts']))
    return dict(time_base=s['time_base'], actual_frame_pts=pts, profile=s)


def decode_rail(row):
    codes = []
    measured = []
    for idx in range(28):
        x = idx * 64 + 32
        px = [row[y * PX + x + dx] for y in range(29, 34) for dx in [-2, -1, 0, 1, 2]]
        lo, hi = min(px), max(px)
        assert hi <= 100 or lo >= 155, (idx, lo, hi)
        codes.append(lo >= 155)
        measured.append([lo, hi])
    assert codes[:2] == [True, False] and codes[26:] == [False, True], codes
    assert all(x != y for x, y in zip(codes[2:14], codes[14:26])), codes
    return sum(int(x) << i for i, x in enumerate(codes[2:14])), measured


def ids(path, count):
    vf = ('[0:v:0]extractplanes=y,split=2[a][b];[a]crop=1792:64:384:96[a1];'
          '[b]crop=1792:64:384:1280[b1];[a1][b1]vstack=inputs=2[out]')
    p = Popen(['ffmpeg', '-v', 'error', '-nostdin', '-threads', '2', '-i', str(path),
               '-filter_complex_threads', '1', '-filter_complex', vf, '-map', '[out]',
               '-an', '-fps_mode', 'passthrough', '-c:v', 'rawvideo', '-pix_fmt', 'gray',
               '-threads:v', '1', '-f', 'rawvideo', 'pipe:1'], stdout=PIPE, stderr=PIPE)
    lst = []
    neutral_high = 255
    neutral_low = 0
    try:
        assert p.stdout is not None and p.stderr is not None
        while clip := p.stdout.read(BARS):
            assert len(clip) == BARS and len(lst) < count, (path, len(clip), len(lst))
            a, ra = decode_rail(memoryview(clip)[:PX*RH])
            b, rb = decode_rail(memoryview(clip)[PX*RH:])
            assert a == b, (path, len(lst), a, b)
            lst.append(a)
            for lo, hi in ra + rb:
                if lo >= 155:
                    neutral_high = min(neutral_high, lo)
                else:
                    neutral_low = max(neutral_low, hi)
        assert p.wait(timeout=20) == 0, p.stderr.read()
        assert len(lst) == count
    finally:
        if p.poll() is None:
            p.kill()
            p.wait(timeout=10)
    return dict(decoded_ordinals=lst, min_high_y=neutral_high, max_low_y=neutral_low,
                max_streamed_raw_buffer_bytes=BARS)


def coded_video_packets(path):
    d=probe(path,'v:0','-show_packets','-show_data_hash','sha256','-show_entries','packet=pts,duration,data_hash')['packets']
    by_pts={k['pts']:(k['duration'],k['data_hash']) for k in d}
    assert len(by_pts)==len(d)==120 and all(x[1].startswith('SHA256:') for x in by_pts.values())
    return by_pts


def compare_decoded_same_edit(a,b):
    # If two encodes of the same edit differ in file bytes, report whether
    # decoded pictures match. CRF17/VBR can be lossy; this diagnostic does
    # not substitute for the independent exact source-ID/timing/AAC checks.
    def raw(path):
        return Popen(['ffmpeg','-nostdin','-v','error','-threads','2','-i',str(path),'-map','0:v:0','-an',
                      '-pix_fmt','yuv420p','-fps_mode','passthrough','-threads:v','1','-c:v','rawvideo','-f','rawvideo','pipe:1'],stdout=PIPE,stderr=PIPE)
    width=W*H*3//2;pa=raw(a);pb=raw(b);different=[]
    try:
        assert pa.stdout is not None and pb.stdout is not None and pa.stderr is not None and pb.stderr is not None
        for i in range(120):
            x,y=pa.stdout.read(width),pb.stdout.read(width)
            assert len(x)==len(y)==width, ('truncated decoded picture',i)
            if x!=y:different.append(i)
        assert not pa.stdout.read(1) and not pb.stdout.read(1)
        assert pa.wait(timeout=20)==0,pa.stderr.read()
        assert pb.wait(timeout=20)==0,pb.stderr.read()
    finally:
        for p in (pa,pb):
            if p.poll() is None:p.kill();p.wait(timeout=10)
    return dict(compared_video_bytes=120*width,decoded_differing_frame_indices=different,decoded_exact=not different)


def audio(path):
    raw = cmd('ffmpeg', '-v', 'error', '-threads', '1', '-nostdin', '-i', path,
              '-map', '0:a:0', '-vn', '-c:a', 'pcm_f32le', '-f', 'f32le', 'pipe:1')
    assert len(raw) >= 8 * PAIRS and len(raw) % 8 == 0
    d = probe(path, 'a:0', '-show_streams', '-show_packets', '-show_data_hash', 'sha256',
              '-show_entries', 'stream=codec_name,channels,sample_rate,time_base,start_pts,duration_ts:packet=pts,dts,duration,size,data_hash')
    s, = d['streams']
    assert (s['codec_name'], int(s['channels']), int(s['sample_rate']), Fraction(s['time_base']), s['start_pts'], s['duration_ts']) == ('aac', 2, RATE, Fraction(1, RATE), 0, PAIRS)
    exact = [[q.get(k) for k in ('pts', 'dts', 'duration', 'size', 'data_hash')] for q in d['packets']]
    assert all(isinstance(q[-1], str) and q[-1].startswith('SHA256:') for q in exact)
    assert exact[0][0] <= 0 and exact[-1][0] + exact[-1][2] == PAIRS, exact[-1]
    summary = dict(packets=exact, logical_pairs=PAIRS, decoded_pairs=len(raw)//8,
                   logically_decoded_pcm_sha=sha256(raw[:PAIRS*8]).hexdigest(),
                   all_decoded_pcm_sha=sha256(raw).hexdigest())
    return raw, summary


def waveform(wav):
    with wave.open(str(wav), 'rb') as f:
        assert (f.getframerate(), f.getnchannels(), f.getsampwidth()) == (RATE, 2, 2)
        assert 52800 <= f.getnframes() <= 2 * RATE
        out = list(iter_unpack('<hh', f.readframes(f.getnframes())))
    nz = [i for i, x in enumerate(out[:52800]) if any(x)]
    assert all(any(a <= i < a + w for a, _, w in MARKS) for i in nz)
    assert all(sum(out[i] != (0, 0) for i in range(a, a + w)) > w//2 for a, _, w in MARKS)
    return out


def locate(raw, wav):
    pcm = list(iter_unpack('<ff', raw[:PAIRS*8]))
    result = []
    for src, program, count in MARKS:
        x = wav[src:src+count]
        e = sum(a*a+b*b for a,b in x)
        def correlation(lag):
            xx = pcm[program+lag:program+lag+count]
            s = sum(c*c+d*d for c,d in xx)
            return sum(a*c+b*d for (a,b),(c,d) in zip(x,xx))/sqrt(e*s) if s else -1.
        corr, lag = max((correlation(j),j) for j in range(-SEARCH_RADIUS,SEARCH_RADIUS+1))
        assert corr >= CORRELATION_MIN and abs(lag) <= MAX_ACCEPTABLE_LAG_SAMPLES, (src, program, lag, corr)
        result.append(dict(source_wav_pair=src, exact_program_pair=program, visual_frame=program//400,
                           offset_within_frame=program%400, marker_pairs=count, independent_aac_lag_pairs=lag,
                           decoded_vs_wav_correlation=corr))
    return result


def compare_projects(initial, edited, portable_dir, video, wav):
    d0 = json.loads(initial.read_text())
    d1 = json.loads(edited.read_text())
    p = portable_dir/'Project.kadrs'
    manifest = json.loads((portable_dir/'KADRS-PORTABLE.json').read_text())
    d2 = json.loads(p.read_text())
    assert manifest['project'] == 'Project.kadrs' and manifest['project_sha256'] == digest(p)
    expected = {digest(f): f for f in (video,wav)}
    assert len(manifest['assets']) == len(expected) == 2
    for a in manifest['assets']:
        where = PurePosixPath(a['path']); assert len(where.parts)==2 and where.parts[0]=='media'
        asset = portable_dir/a['path']; assert asset.resolve().is_relative_to(portable_dir.resolve())
        assert asset.stat().st_size==a['bytes'] and digest(asset)==a['sha256'] and a['sha256'] in expected
    assert len({a['sha256'] for a in manifest['assets']})==2
    t0,t1,t2 = [d['timeline'] for d in (d0,d1,d2)]
    for t, win, expect_native in ((t0, [(0,36),(60,108),(132,168)],False),
                                  (t1, [(0,36),(61,109),(132,168)],True),
                                  (t2, [(0,36),(61,109),(132,168)],True)):
        assert t['base']['width']==W and t['base']['height']==H and t['base']['fps']==FPS
        lane = t.get('native_v1')
        if expect_native:
            assert lane and lane['fps']==FPS and len(lane['clips'])==3
            assert [(a['source_in'],a['source_out']) for a in lane['clips']]==win
            assert all(a['gap']==0 for a in lane['clips'])
        else:
            assert lane is None and not t.get('v1_gaps')
            recorded=[(Fraction(a['in_ms']*FPS,1000),Fraction(a['out_ms']*FPS,1000))
                      for a in t['base']['clips']]
            assert recorded==win, (recorded,win)
        a,=t['audio']; assert (a['track'],a['start_ms'],a['in_ms'],a['out_ms'],a['gain'])==(0,50,200,1100,.75)
    last=copy.deepcopy(d2)
    for old,new in zip(t1['base']['clips'],last['timeline']['base']['clips']):
        reference=portable_dir/new['media']['path']; assert reference.resolve().is_relative_to(portable_dir.resolve())
        assert digest(reference)==digest(video);new['media']['path']=old['media']['path']
    for old,new in zip(t1['audio'],last['timeline']['audio']):
        reference=portable_dir/new['path']; assert reference.resolve().is_relative_to(portable_dir.resolve())
        assert digest(reference)==digest(wav);new['path']=old['path']
    assert last==d1, 'Portable changed more than asset locators'
    assert t0['audio']==t1['audio'], 'Slip unexpectedly changed A1 model'
    assert t0['base']['clips'][0]==t1['base']['clips'][0] and t0['base']['clips'][2]==t1['base']['clips'][2]
    return dict(project_versions=[d['version'] for d in (d0,d1,d2)], two_exact_remapped_assets=manifest['assets'],
                project_sha=digest(p), initial_sha=digest(initial), edited_sha=digest(edited))


def positive(a):
    out=dict(pins=dict(fps=FPS, canvas=[W,H], samples_per_frame=400))
    for role, p, expected in [('source',a.source,list(range(a.source_count))),('before',a.before,PAPER_BASE),('after',a.after,PAPER_SLIP),('portable',a.portable_export,PAPER_SLIP)]:
        f=frames(p,FPS,len(expected)); v=ids(p,len(expected)); assert v['decoded_ordinals']==expected, (role, v['decoded_ordinals'],expected)
        out[role]=dict(file_sha=digest(p), bytes=p.stat().st_size,**f,**v)
    identical=out['after']['file_sha']==out['portable']['file_sha']
    assert out['after']['file_sha']!=out['before']['file_sha']
    if identical:
        out['portable_video_equality']=dict(entire_mp4_sha_equal=True)
    else:
        x,y=coded_video_packets(a.after),coded_video_packets(a.portable_export)
        assert set(x)==set(y) and all(x[k][0]==y[k][0] for k in x)
        out['portable_video_equality']=dict(entire_mp4_sha_equal=False,
            differing_h264_packet_payloads=sum(x[k][1]!=y[k][1] for k in x),
            **compare_decoded_same_edit(a.after,a.portable_export))
    before,b=audio(a.before); after,c=audio(a.after); port,d=audio(a.portable_export)
    assert b==c==d and before==after==port
    out['audio']=b
    out['audio_markers']=locate(port,waveform(a.audio_source))
    out['project']=compare_projects(a.initial_project,a.edited_project,a.portable_dir,a.source,a.audio_source)
    return out


def negative(a):
    source=frames(a.source,60,60); export=frames(a.export,120,120)
    seq=ids(a.source,60); repeated=ids(a.export,120)
    assert seq['decoded_ordinals']==list(range(60))
    assert repeated['decoded_ordinals']==[i for i in range(60) for _ in range(2)]
    return dict(source=dict(**source,**seq), export=dict(**export,**repeated), physical_unique=60, adjacent_repeats=60)


def vbr(a):
    s=frames(a.export,120,120)
    d=probe(a.export,'v:0','-show_packets','-show_entries','packet=size,pts,duration')
    total=sum(int(q['size']) for q in d['packets']);assert len(d['packets'])==120
    duration=int(s['profile']['duration_ts'])*Fraction(s['time_base']);assert duration>0
    return dict(configured_target_kbps=a.target_kbps, duration=str(duration), video_only_payload_bytes=total,
                actual_video_payload_kbps=float(Fraction(total*8,1000)/duration),
                entire_file_bytes=a.export.stat().st_size, sha256=digest(a.export))


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--json', type=Path, required=True)
    p=parser.add_subparsers(dest='mode', required=True)
    w=p.add_parser('positive')
    for x in ('source','audio-source','before','after','portable-export','initial-project','edited-project','portable-dir'):
        w.add_argument(f'--{x}',type=Path,required=True)
    w.add_argument('--source-count',type=int,default=180)
    n=p.add_parser('negative');n.add_argument('--source',type=Path,required=True);n.add_argument('--export',type=Path,required=True)
    b=p.add_parser('vbr');b.add_argument('--export',type=Path,required=True);b.add_argument('--target-kbps',type=int,required=True)
    a=parser.parse_args(); result={'positive':positive,'negative':negative,'vbr':vbr}[a.mode](a)
    with a.json.open('x') as out:
        json.dump(result,out,ensure_ascii=False,indent=2);out.write('\n')
    print(a.mode, digest(a.json), a.json)


if __name__ == '__main__':
    main()
