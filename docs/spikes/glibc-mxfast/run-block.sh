#!/bin/sh
# run-block.sh <base|mx0> - one block in a throwaway low-priority lhmc-bench container (cpu weight 20, unpinned,
# so interactive sessions win CPU; arms are interleaved by measure.mjs so residual host load hits both arms).
set -eu
H=$(cd "$(dirname "$0")" && pwd); L=<code-root>/research/live-host-measurement-confounds
case ${1:?arm} in base) tun= ;; mx0) tun=glibc.malloc.mxfast=0 ;; *) echo "arm?" >&2; exit 2 ;; esac
blk=$(mktemp -d /tmp/cvmx-blk.XXXXXX); trap 'rm -rf "$blk"' EXIT
docker run --rm --cpu-shares 52 --memory 1g -e SPIKE_TUNABLES="$tun" -e PASSES="${PASSES:-3}" -e BADMIB="${BADMIB:-75}" -e NOSTATUS="${NOSTATUS:-0}" \
  -v "$L:/lhmc:ro" -v "$H:/spike:ro" -v "$H/bin:/cvbin:ro" -v "$L/var/scratch:/scratch:ro" -v "$blk:/blk" \
  lhmc-bench sh /spike/block.sh
