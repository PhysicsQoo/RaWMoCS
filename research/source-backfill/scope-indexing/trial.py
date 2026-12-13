from pathlib import Path
import sys
sys.path.insert(0,str(Path(__file__).resolve().parent.parent/'p7'))
from paired import *
def bench(k,m,i=0,tag='shapes'):
 opt={'MODE':m,'SHAPE_STATS':'1'}
 if 'index' in m:opt['SCOPE_INDEX']='1'
 if 'reuse' in m:opt['SCOPE_REUSE']='1'
 if 'grid' in m:opt['LOCAL_GRID']='1'
 x=run(k,'ref','stock' if m=='orig' else 'scan',i,tag,bin='shape',extra=opt)
 print(k,m,re.findall(r'SCOPE_REUSE .+',x['err']),re.findall('choose_ns: (\\d+)',x['err']),flush=True)
 return x
if __name__=='__main__':
 for k in ['7e49','761f']:
  for m in ['index-reuse','off']+(['index'] if k=='761f' else []):
   x=bench(k,m)
   old=next(a for a in map(json.loads,(D6/'mixed.jsonl').open()) if a['id'].startswith(k))
   assert signature(x)==signature(old)
