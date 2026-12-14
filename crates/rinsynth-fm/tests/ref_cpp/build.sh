#!/bin/sh
# Build the msfa reference renderer used by tests/golden_dx7.rs.
#
# Expects a checkout of the dexed sources (Apache-2.0); only files under
# source/msfa are needed, plus a stub for ../debugger/Logger.h.
#
#   MSFA_SRC=/path/to/dexed/source/msfa ./build.sh [/tmp/msfa_ref]
#
# The golden test looks for the binary at /tmp/msfa_ref/msfa_ref and
# skips the comparison when it is absent.

set -e
MSFA_SRC="${MSFA_SRC:-/tmp/dexed-src/source/msfa}"
OUT="${1:-/tmp/msfa_ref}"
DST="$OUT/source"

mkdir -p "$DST/msfa" "$DST/debugger"
cp "$MSFA_SRC"/{env.cc,env.h,sin.cc,sin.h,exp2.cc,exp2.h,freqlut.cc,freqlut.h,fm_core.cc,fm_core.h,fm_op_kernel.cc,fm_op_kernel.h,lfo.cc,lfo.h,pitchenv.cc,pitchenv.h,synth.h,aligned_buf.h,controllers.h,porta.cpp,porta.h} "$DST/msfa/"
# env.cc / controllers.h pull in dexed's logger — a no-op stub suffices.
cat > "$DST/debugger/Logger.h" <<'EOF'
#ifndef DEBUGGER_LOGGER_H
#define DEBUGGER_LOGGER_H
#define LOGGER(...) ((void)0)
#define TRACE(...) ((void)0)
#endif
EOF
cp "$(dirname "$0")/main.cpp" "$OUT/main.cpp"
g++ -O2 -I "$DST" -o "$OUT/msfa_ref" "$OUT/main.cpp" \
    "$DST"/msfa/{env.cc,sin.cc,exp2.cc,freqlut.cc,fm_core.cc,fm_op_kernel.cc,lfo.cc,pitchenv.cc}
echo "built $OUT/msfa_ref"
