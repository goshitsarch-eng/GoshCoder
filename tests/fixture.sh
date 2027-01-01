#!/bin/sh
set -eu
dir=$(mktemp -d)
git init -qb main "$dir/src"
echo 0 > "$dir/src/solution.txt"
echo 0 > "$dir/src/other.txt"
printf 'package sample.code\nfn main() i32 { 0 }\n' > "$dir/src/example.fn"
mkdir -p "$dir/src/Sources/Math" "$dir/src/Tests/Math" "$dir/src/docs"
printf '0\n' > "$dir/src/Sources/Math/Result.fn"
printf 'fixture test\n' > "$dir/src/Tests/Math/Expected.txt"
printf 'Reference-Number-42\n' > "$dir/src/docs/Reference.txt"
ln -s ../solution.txt "$dir/src/docs/link"
git -C "$dir/src" add Sources Tests docs solution.txt other.txt example.fn
git -C "$dir/src" -c maintenance.auto=false -c user.name=Fixture -c user.email=test@example.invalid commit -qm base
# Transfer reachable objects only. A local copy can race Git maintenance.
git clone -q --bare --no-local "$dir/src" "$dir/work"
git -C "$dir/work" remote remove origin
cp -R tests/policy "$dir/work/"
echo "$dir/work"
