.PHONY: build test
build:
	foundationc check .
	foundation build . --native native.c -o goshcoder

test: build
	foundation test . --native native.c
	sh tests/probes/check.sh
	python3 tests/integration.py
