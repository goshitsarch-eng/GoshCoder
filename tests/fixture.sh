#!/bin/sh
set -eu
dir=$(mktemp -d)
git init -qb main "$dir/src"
echo 0 > "$dir/src/solution.txt"
echo 0 > "$dir/src/other.txt"
printf 'package sample.code\nfn main() i32 { 0 }\n' > "$dir/src/example.fn"
git -C "$dir/src" add solution.txt other.txt example.fn
git -C "$dir/src" -c user.name=Fixture -c user.email=test@example.invalid commit -qm base
git clone -q --bare "$dir/src" "$dir/work"
git -C "$dir/work" remote remove origin
cp -R tests/policy "$dir/work/"
echo "$dir/work"
