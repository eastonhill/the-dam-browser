#!/bin/bash
B=$1; N=20000000
m() { perf stat -x, -e instructions:u $B -e "$2" 2>&1 >/dev/null | awk -F, -v n="$1" -v it="$N" '{printf "%-34s %7.1f instr/iter\n", n, $1/it}'; }
m "read via array, 1 shape" "(()=>{ const a=[{x:1},{x:2},{x:3},{x:4}]; let s=0; for (let i=0;i<$N;i++){ s += a[i&3].x } return s })()"
m "read via array, 2 shapes" "(()=>{ const a=[{x:1},{y:0,x:2},{x:3},{y:0,x:4}]; let s=0; for (let i=0;i<$N;i++){ s += a[i&3].x } return s })()"
m "read via array, 4 shapes" "(()=>{ const a=[{x:1},{y:0,x:2},{z:0,x:3},{w:0,x:4}]; let s=0; for (let i=0;i<$N;i++){ s += a[i&3].x } return s })()"
m "write via array, 2 shapes" "(()=>{ const a=[{x:1},{y:0,x:2},{x:3},{y:0,x:4}]; for (let i=0;i<$N;i++){ a[i&3].x = i } return a[0].x })()"
m "method on proto, 2 shapes" "(()=>{ class P{ m(){ return 1 } } const p=new P(), q=new P(); q.k=1; const a=[p,q,p,q]; let s=0; for (let i=0;i<$N;i++){ s += a[i&3].m() } return s })()"
m "alloc {x,y} + read" "(()=>{ let s=0; for (let i=0;i<$N;i++){ const o={x:i,y:1}; s += o.x } return s })()"
m "method call p.inc(1)" "(()=>{ const p={n:0, inc(d){ this.n += d }}; for (let i=0;i<$N;i++){ p.inc(1) } return p.n })()"
m "closure call" "(()=>{ let n=0; const inc=(d)=>{ n += d }; for (let i=0;i<$N;i++){ inc(1) } return n })()"
