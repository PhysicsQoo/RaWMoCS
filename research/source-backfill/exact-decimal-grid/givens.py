from bench import *
def chain(n,flip,depth=1):
 # Compile a number-conserving real Givens gate via a controlled rotation
 # and independently as two commuting Pauli gadgets.
 def cx(i,j):return f'cx q[{i}],q[{j}];'
 def h(i):return f'h q[{i}];'
 def y(i,a):return f'ry({a}) q[{i}];'
 def gadget(i,j,t):
  return [f'rx(pi/2) q[{i}];',h(j),cx(i,j),f'rz({t}) q[{j}];',cx(i,j),h(j),f'rx(-pi/2) q[{i}];']
 a=[];c=[]
 for d in range(depth):
  for i in (range(n-1) if not d%2 else reversed(range(n-1))):
   j=i+1;t=(2*i+3+d)/64
   a.extend([cx(i,j),y(i,t),cx(j,i),y(i,-t),cx(j,i),cx(i,j)])
   c+=gadget(i,j,t)+gadget(j,i,-t)
 return register(f'giv{n}_{depth}_{flip}',n,a,c,flip)
def register(key,n,a,c,flip):
 paths=[]
 for i,program in enumerate([a,c]):
  if i and flip:program.append('rz(0.375) q[0];')
  p=D6/f'{key}-{i}.qasm'
  p.write_text('\n'.join(['OPENQASM 2.0;','include "qelib1.inc";',f'qreg q[{n}];',*program])+'\n')
  paths.append(p)
 cases.append(dict(id=key,strategy='proportional',inputs=list(map(str,paths)),input_sha=[hashlib.sha256(p.read_bytes()).hexdigest() for p in paths]))
 return key
if __name__=='__main__':
 for n in (5,12):
  for b in (0,1):
   k=chain(n,b)
   for enc in ('ref','aff'):
    for m in ('grid','stock'):
     x=run(k,enc,m,tag='giv',cap=True)
     if x['rc'] or 'solver_invoked=false' in x['out'] or 'Timeout' in x['out']:break
    if 'solver_invoked=false' in x['out']:break
