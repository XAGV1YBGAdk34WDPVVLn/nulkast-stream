.PHONY: help image test check-win build-win release install-win dist clean

VERSION := $(shell sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
HOST_UID := $(shell id -u)
HOST_GID := $(shell id -g)
RELEASE_ZIP := nulkast-v$(VERSION)-windows-x86_64.zip

WIN_USER ?= $(shell cmd.exe /c "echo %USERNAME%" 2>/dev/null | tr -d '\r\n')
WIN_INSTALL_DIR := /mnt/c/Users/$(WIN_USER)/AppData/Local/Programs/NulKast

help:
	@echo "NulKast v$(VERSION) — Dockerized Build & Release Targets"
	@echo "  make test         Run all Rust unit tests inside Docker"
	@echo "  make check-win    Type-check Windows x86_64 target inside Docker"
	@echo "  make build-win    Build standalone Windows binary -> dist/nulkast.exe"
	@echo "  make release      Test + build dist/nulkast.exe + ZIP bundle + SHA256SUMS.txt"
	@echo "  make install-win  (WSL2) Build & install to %LOCALAPPDATA%\\Programs\\NulKast + Start Menu"
	@echo "  make clean        Remove Docker build volumes and dist/"

image:
	docker compose build builder

test: image
	docker compose run --rm builder cargo test -- --nocapture

check-win: image
	docker compose run --rm builder cargo check --target x86_64-pc-windows-gnu

build-win: image
	docker compose run --rm builder sh -c "\
		cargo build --release --target x86_64-pc-windows-gnu && \
		mkdir -p /workspace/dist && \
		cp /workspace/target/x86_64-pc-windows-gnu/release/nulkast.exe /workspace/dist/nulkast.exe && \
		chown -R $(HOST_UID):$(HOST_GID) /workspace/dist && \
		ls -lh /workspace/dist/nulkast.exe"

release: test
	docker compose run --rm builder sh -c "\
		cargo build --release --target x86_64-pc-windows-gnu && \
		mkdir -p /workspace/dist && \
		cp /workspace/target/x86_64-pc-windows-gnu/release/nulkast.exe /workspace/dist/nulkast.exe && \
		rm -f /workspace/dist/$(RELEASE_ZIP) /workspace/dist/SHA256SUMS.txt && \
		zip -j /workspace/dist/$(RELEASE_ZIP) /workspace/dist/nulkast.exe /workspace/README.md /workspace/LICENSE && \
		(cd /workspace/dist && sha256sum $(RELEASE_ZIP) nulkast.exe > SHA256SUMS.txt) && \
		chown -R $(HOST_UID):$(HOST_GID) /workspace/dist && \
		ls -lh /workspace/dist"

install-win: build-win
	@test -n "$(WIN_USER)" || (echo "Error: Could not detect Windows username. Run: make install-win WIN_USER=<YourWindowsUser>" && exit 1)
	mkdir -p "$(WIN_INSTALL_DIR)"
	cp dist/nulkast.exe "$(WIN_INSTALL_DIR)/nulkast.exe"
	powershell.exe -NoProfile -NonInteractive -InputFormat None -Command '$$ws = New-Object -ComObject WScript.Shell; $$sc = $$ws.CreateShortcut("$$env:APPDATA\Microsoft\Windows\Start Menu\Programs\NulKast.lnk"); $$sc.TargetPath = "$$env:LOCALAPPDATA\Programs\NulKast\nulkast.exe"; $$sc.WorkingDirectory = "$$env:LOCALAPPDATA\Programs\NulKast"; $$sc.IconLocation = "$$env:LOCALAPPDATA\Programs\NulKast\nulkast.exe,0"; $$sc.Description = "NulKast - Zero-Copy NVIDIA Game Streamer"; $$sc.Save(); Start-Process -FilePath ie4uinit.exe -ArgumentList "-show" -NoNewWindow -ErrorAction SilentlyContinue' < /dev/null

dist: release

clean:
	docker compose down -v
	rm -rf dist
