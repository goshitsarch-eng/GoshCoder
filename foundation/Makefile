.PHONY: build check test reproduce
check:
	foundationc check .
	foundationc format --check .
	foundationc lint .

build: check
	foundationc build . --backend c --native native.c -o goshcoder

test: build
	foundation test . --backend c --native native.c
	sh tests/probes/check.sh
	python3 tests/integration.py
	python3 tests/terminal.py
	python3 tests/finance.py
	python3 tests/protocols.py
	python3 tests/live/test_boundary.py

reproduce:
	sh tests/reproduce.sh

.PHONY: audit
audit:
	python3 audit/index.py
	git diff --exit-code -- audit/*.tsv

.PHONY: linux-test local-acceptance
linux-test:
	sh tests/linux.sh

local-acceptance: test
	python3 tests/package.py
	python3 tests/catalog.py --all
	python3 tests/stress.py
	sh tests/reproduce.sh

.PHONY: dev-package
dev-package: build
	python3 tests/package.py
	python3 tools/dev_archive.py
