#!/bin/bash
for i in 1 2 3; do "$@" 2>/dev/null; done | awk -F'\t' '{split($2,a," "); if(!($1 in m) || a[1]<m[$1]) m[$1]=a[1]; if(!($1 in o)) {o[$1]=n++; k[n-1]=$1}} END{for(i=0;i<n;i++) printf "%-26s %6d ms\n", k[i], m[k[i]]}'
