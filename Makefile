.PHONY: image test check-win build-win install-win dist clean

WIN_USER ?= $(shell cmd.exe /c "echo %USERNAME%" 2>/dev/null | tr -d '\r\n')
WIN_INSTALL_DIR := /mnt/c/Users/$(WIN_USER)/AppData/Local/Programs/NulKast

image:
	docker compose build builder

test: image
	docker compose run --rm builder cargo test -- --nocapture

check-win: image
	docker compose run --rm builder cargo check --target x86_64-pc-windows-gnu

build-win: image
	docker compose run --rm builder sh -c "cargo build --release --target x86_64-pc-windows-gnu && mkdir -p /workspace/dist && cp /workspace/target/x86_64-pc-windows-gnu/release/nulkast.exe /workspace/dist/nulkast.exe && ls -lh /workspace/dist/nulkast.exe"

install-win: build-win
	mkdir -p "$(WIN_INSTALL_DIR)"
	cp dist/nulkast.exe "$(WIN_INSTALL_DIR)/nulkast.exe"
	powershell.exe -NoProfile -NonInteractive -InputFormat None -Command '$$ws = New-Object -ComObject WScript.Shell; $$sc = $$ws.CreateShortcut("$$env:APPDATA\Microsoft\Windows\Start Menu\Programs\NulKast.lnk"); $$sc.TargetPath = "$$env:LOCALAPPDATA\Programs\NulKast\nulkast.exe"; $$sc.WorkingDirectory = "$$env:LOCALAPPDATA\Programs\NulKast"; $$sc.Description = "NulKast - Zero-Copy NVIDIA Game Streamer"; $$sc.Save()' < /dev/null

dist: build-win

clean:
	docker compose down -v
	rm -rf dist
