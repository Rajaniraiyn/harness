#!/bin/sh
# Both on the same made-up input: parity/run.sh KIND STEPS SEED...
kind=$1 steps=$2; shift 2
rust=parity/rust/target/release/parity
dir=build/parity
[ -x $dir/run ] || { echo "build first"; exit 1; }
for s; do
  (
    $rust $kind $s $steps > $dir/$kind.$s.rust; $dir/run $kind $s $steps > $dir/$kind.$s.blood
    if cmp -s $dir/$kind.$s.rust $dir/$kind.$s.blood; then echo "$kind $s: same, $(wc -c < $dir/$kind.$s.rust) bytes"; rm $dir/$kind.$s.*
    else echo "$kind $s: NOT the same: $dir/$kind.$s.*"; touch $dir/failed; fi
  ) &
done
wait
! rm $dir/failed 2>/dev/null
