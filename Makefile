.PHONY: build test install run clean

build:
	chmod +x scripts/bundle.sh
	./scripts/bundle.sh

test:
	cargo test

install: build
	pkill -x feather-bar 2>/dev/null || true
	rm -rf /Applications/FeatherBar.app
	cp -R dist/FeatherBar.app /Applications/
	@echo "Installed FeatherBar.app to /Applications"

run:
	open /Applications/FeatherBar.app

clean:
	cargo clean
	rm -rf dist
