from pathlib import Path
import sys
sys.path.insert(0,str(Path(__file__).resolve().parent.parent/'p7'))
from paired import *
def execute(k,arm='id',e='ref',i=0,tag='mixed',capture=False):
 opts={'MODE':arm}
 if 'id' in arm:opts.update(VALUE_IDS='1',ID_STATS='1')
 if 'grid' in arm:opts.update(LOCAL_GRID='1')
 if 'rank' in arm:opts.update(LOCAL_GRID='1',PIVOT_LOAD='first')
 if e=='both':opts.update(TURN_SINGLE='1',TURN_SIGN='1')
 if capture:opts['CAPTURE']=str(D6/(k+'-'+e+'-m'+arm))
 x=run(k,e,'stock' if arm=='stock' else 'scan',i,tag,bin='mixed',extra=opts)
 print(arm,re.findall(r'VALUE_IDS .+',x['err']),re.findall('execute_ns: (\\d+)',x['err']),flush=True)
 return x
if __name__=='__main__':
 for k in ('e01c','7e49','761f'):
  a=execute(k,'id',capture=True)
  b=execute(k,'off',capture=True)
  assert signature(a)==signature(b)
