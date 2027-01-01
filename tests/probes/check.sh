#!/bin/sh
set -eu
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
"${CC:-cc}" -std=c11 -Wall -Wextra -Werror tests/probes/native.c native.c -o "$dir/probe"
cp tests/probes/transitions.fn tests/probes/platform.fn src/gates.fn "$dir"
cd "$dir"
printf ab | ./probe
foundationc run platform.fn
# A well-formed transition can still be invalid at runtime.
foundationc run transitions.fn
sed 's/from Verified to Accepted/from Unknown to Accepted/' transitions.fn > invalid.fn
if foundationc check invalid.fn >result 2>&1; then exit 1; fi
grep 'FDN1210.*unknown state Unknown' result
cp gates.fn moved.fn
cat >>moved.fn <<'MOVE'
fn submit($change candidate) void { discard change }
fn main() i32 {
    const change = candidate { oid = "abc" }
    submit($change)
    print(change.oid)
    0
}
MOVE
if foundationc check moved.fn >result 2>&1; then exit 1; fi
grep 'FDN2065.*moved binding change' result
probe(){
    cat gates.fn > case.fn
    echo "fn main() i32 { const work = candidate { oid = \"abc\" }
    const proof = verified { source = work evidence = \"log\" }
    $1
    0 }" >> case.fn
    if foundationc check case.fn >result 2>&1; then
        test "$2" = pass
    else
        cat result
        test "$2" = fail && grep -q FDN2011 result || exit 1
    fi
}
probe 'print(mergeObject(reviewed { tested = proof verdict = "ok" }))' pass
probe 'print(mergeObject(proof.source))' fail
probe 'print(mergeObject(proof))' fail
probe 'print(mergeObject(reviewed { tested = proof.source verdict = "ok" }))' fail

# Check visibility from a real dependency, independently of same-package type errors.
mkdir -p worker/src engine/src
cp gates.fn engine/src/
cat >engine/foundation.package <<'MANIFEST'
format foundation.package/v1
name gosh.coder
version 1.0.0
sdk 1.7.11
source src
MANIFEST
cd worker
cat >foundation.package <<'MANIFEST'
format foundation.package/v1
name test.worker
version 1.0.0
sdk 1.7.11
source src
dependency gosh.coder 1.0.0 path ../engine
MANIFEST
cat >foundation.lock <<'LOCK'
format foundation.lock/v1
root test.worker 1.0.0
target macos
package gosh.coder 1.0.0 sha256:0000000000000000000000000000000000000000000000000000000000000000 path ../engine
edge test.worker gosh.coder
LOCK
if [ "$(uname -s)" = Linux ]; then sed -i "s/target macos/target linux/" foundation.lock; fi
foundation package update . --offline
for type in candidate verified reviewed; do
    cat >src/main.fn <<CASE
package test.worker
import gosh.coder
fn main() i32 {
    const forged = coder.$type {}
    discard forged
    0
}
CASE
    if foundationc check . >result 2>&1; then exit 1; fi
    grep "FDN3008.*gosh.coder.$type is not exported" result
done
