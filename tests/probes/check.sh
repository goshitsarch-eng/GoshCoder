#!/bin/sh
set -eu
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
cp tests/probes/platform.fn src/gates.fn "$dir"
cd "$dir"
foundationc run platform.fn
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
