from pathlib import Path
import sys,re
D6=Path(__file__).resolve().parent
sys.path.insert(0,str(D6.parent/'p5'))
from heisenberg import *
def run(k,enc,mode,i=0,tag='pilot',cap=False,bin='grid',extra={}):
 env={'INC':'1','MUL':'1','LIFT':'1','NEIGHBORS':'1','LOCAL':'1','CARD':'both','ADMIT':'1','ARM':enc,'ADAPTIVE_WMC':'1','INDEX_SCORE':'1','MIX_BASIS':'open','TWINS':'auto','POSTINGS':'1','BACK':mode}
 if enc=='aff':
  del env['ADAPTIVE_WMC']
  env.update(AFFINE_BLOCKS='1',AFFINE_NET='parity')
 if enc=="plain":env.update(SPECTRUM="spectrum")
 if enc=='cascade':env.update(CASCADE='1',AFFINE_NET='parity')
 if mode=='grid':env['LOCAL_GRID']='1'
 if cap:env['CAPTURE']=str(D6/f'{k}-{enc}-{mode}')
 if mode=='stock':binary='../p3/lookup'
 else:binary='../p6/'+bin
 x=trial(k,'flat' if enc=='flat' else 'cost','gpmc' if mode=='gpmc' else 'rawmocs','../p6/'+tag,i,binary=binary,more={**env,**extra})
 print('CASE',k,enc,mode,x['out'].strip(),round(x['wall']/1e6,3),re.findall(r'local_ns: (\d+)',x['err']),re.findall(r'width: (\d+), work: (\d+)',x['err']),flush=True)
 return x
def signature(x):
 return (x['out'],re.findall(r'COUNT (\w+ \S+ \S+)',x['err']),re.findall(r'PrejoinStats \{ (.*?), plan_ns',x['err']))
if __name__=='__main__':
 for b in (0,1):magnet(16,b)
 for k in ['mag16_0','mag16_1','ac83','e01c','7e49','466d','6424','46d4']:
  for enc in ['ref','aff'] if k[:3]=='mag' or k in ('ac83','e01c') else ['ref']:
   rows=[run(k,enc,m,cap=True) for m in ['scan','grid']]
   assert signature(rows[0])==signature(rows[1])
