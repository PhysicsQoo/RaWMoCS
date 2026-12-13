from trial import *
for i in range(7):
 for k in ('761f','7e49','ac83','e01c')[::(-1)**i]:
  x,y=[bench(k,m,i,tag='shape7') for m in ['orig','index'][::(-1)**i]]
  assert signature(x)==signature(y)
