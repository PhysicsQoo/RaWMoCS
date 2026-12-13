from givens import *
arms=[]
for b in (0,1):
 arms.append((magnet(16,b),('ref','aff')))
 arms.append((chain(32,b),('ref','plain')))
 arms.append((chain(24,b),('ref','plain')))
for k in ('ac83','e01c','7e49','466d','6424','46d4'):
 arms.append((k,['ref']))
for i in range(7):
 for k,encs in arms[::(-1)**i]:
  for enc in encs[::(-1)**i]:
   a,b,*g=[run(k,enc,m,i,'seven') for m in (['grid','stock'] if i%2 else ['stock','grid'])+(['gpmc'] if len(encs)>1 else [])]
   assert signature(a)==signature(b),(k,a,b)
   assert not g or g[0]['out']==a['out']
