#!/bin/bash
# m.sh <binary> : instructions and cycles per iteration for a few loop shapes
B=$1; N=20000000
m() { perf stat -x, -e instructions:u,cycles:u $B -e "$2" 2>&1 >/dev/null | awk -F, -v n="$1" -v it="$N" 'NR==1{i=$1} NR==2{c=$1} END{printf "%-26s %7.1f instr  %6.1f cycles /iter\n", n, i/it, c/it}'; }
m "empty loop" "(()=>{ for (let i=0;i<$N;i++){} })()"
m "s += i" "(()=>{ let s=0; for (let i=0;i<$N;i++){ s += i } return s })()"
m "s = (s + i*3)|0" "(()=>{ let s=0; for (let i=0;i<$N;i++){ s = (s + i*3)|0 } return s })()"
m "if (i & 1) s++" "(()=>{ let s=0; for (let i=0;i<$N;i++){ if (i & 1) s++ } return s })()"
m "const x = i*2; s += x" "(()=>{ let s=0; for (let i=0;i<$N;i++){ const x = i*2; s += x } return s })()"
m "o.x = o.y + i" "(()=>{ const o={x:0,y:1}; for (let i=0;i<$N;i++){ o.x = o.y + i } return o.x })()"
m "a[i & 7] += 1" "(()=>{ const a=[0,0,0,0,0,0,0,0]; for (let i=0;i<$N;i++){ a[i & 7] += 1 } return a[0] })()"
m "f(i) call" "(()=>{ function f(x){ return x + 1 } let s=0; for (let i=0;i<$N;i++){ s = f(i) } return s })()"
