.PHONY: build check test reproduce
check:
	@test "$$(foundationc --version)" = "foundationc $$(awk '/^sdk /{print $$2}' foundation.package)" || { echo "Use the SDK pinned in foundation.package" >&2; exit 1; }
	sh tools/host.sh foundationc check .
	sh tools/host.sh foundationc format --check .
	sh tools/host.sh foundationc lint .

build: check
	sh tools/host.sh foundationc build . --backend c --native native.c -o "$(CURDIR)/goshcoder"

test: build
	sh tools/host.sh foundation test . --backend c --native native.c
	sh tests/probes/check.sh
	python3 tests/integration.py
	python3 tests/projects.py
	python3 tests/transfer.py
	python3 tests/repair.py
	python3 tests/cadence.py
	python3 tests/profiles.py
	python3 tests/limits.py
	python3 tests/diagnostics.py
	python3 tests/export_atomic.py
	python3 tests/apple.py
	python3 tests/decisions.py
	python3 tests/resolution.py
	python3 tests/reconsideration.py
	python3 tests/questions.py
	python3 tests/standby.py
	python3 tests/library.py
	python3 tests/stream.py
	python3 tests/discovery.py
	python3 tests/attachments.py
	python3 tests/context7.py
	python3 tests/clients.py
	python3 tests/claude.py
	python3 tests/sessions.py
ifeq ($(shell uname -s),Linux)
	python3 tests/resilience.py
	python3 tests/descriptors.py
	python3 tests/monitor.py
	python3 tests/azure.py
	python3 tests/regional.py
	python3 tests/inference.py
	python3 tests/installed_box.py
	python3 tests/headless.py
	python3 tests/headless_schema.py
	python3 tests/worktrees.py
	python3 tests/parallel.py
	python3 tests/criteria.py
	python3 tests/contracts.py
	python3 tests/splice.py
endif
	python3 tests/terminal.py
	python3 tests/finance.py
	python3 tests/protocols.py
	python3 tests/live/test_boundary.py

reproduce:
	sh tools/host.sh sh "$(CURDIR)/tests/reproduce.sh"

.PHONY: linux-test local-acceptance
linux-test:
	sh tests/linux.sh

local-acceptance: test
	python3 tests/package.py
	python3 tests/catalog.py --all
	python3 tests/stress.py
ifeq ($(shell uname -s),Linux)
	python3 tests/endurance.py
	python3 tests/autonomy.py
	python3 tests/dogfood.py
endif
	sh tools/host.sh sh "$(CURDIR)/tests/reproduce.sh"

.PHONY: dev-package
dev-package: build
	python3 tests/package.py
	python3 tools/dev_archive.py

.PHONY: deb-package
deb-package: build
	python3 tests/debian.py
	python3 tools/debian_package.py

.PHONY: windows windows-test windows-package
windows:
	python3 tools/windows_build.py

windows-test: windows-package
	python3 tests/windows.py --app build/windows/goshcoder.exe \
		--archive build/packages/goshcoder-$(shell cat VERSION)-dev-windows-amd64.zip $(WINDOWS_TEST_ARGS)

windows-package:
	python3 tools/windows_build.py --package
