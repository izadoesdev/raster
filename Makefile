APP = target/Raster.app
export MACOSX_DEPLOYMENT_TARGET = 12.0
CLI = $(HOME)/.local/bin/raster
BIN = $(abspath $(APP))/Contents/MacOS
DEST = $(HOME)/Applications/Raster.app
VERSION := $(shell plutil -extract CFBundleShortVersionString raw -o - Info.plist)
ARCHIVE = target/Raster-$(VERSION)-$(shell lipo -archs "$(BIN)/Raster").tar.xz

.PHONY: bundle cli test install package
bundle:
	cargo build --locked --release
	mkdir -p "$(APP)/Contents/MacOS" "$(APP)/Contents/Resources"
	cp Info.plist "$(APP)/Contents/"
	cp Raster.icns "$(APP)/Contents/Resources/"
	install -m 0644 LICENSE "$(APP)/Contents/Resources/Raster-LICENSE.txt"
	install -m 0644 target/swift/checkouts/SwiftTerm/LICENSE "$(APP)/Contents/Resources/SwiftTerm-LICENSE.txt"
	install -m 0755 target/release/raster "$(BIN)/Raster"
	$(CC) -Oz -Wall -Wextra -Werror src/cli/client.c -o "$(BIN)/raster-cli"
	codesign --force --sign - "$(BIN)/raster-cli"
	codesign --force --sign - "$(APP)"
	codesign --verify --strict --deep "$(APP)"

cli: bundle
	mkdir -p "$$(dirname "$(CLI)")"
	@case "$$(readlink "$(CLI)")" in \
	    "$(BIN)/raster-cli") ;; \
	    "$(BIN)/Raster") ln -sfn "$(BIN)/raster-cli" "$(CLI)" ;; \
	    *) ln -s "$(BIN)/raster-cli" "$(CLI)" ;; \
	esac

test: bundle
	RASTER_TEST_CLI="$(BIN)/raster-cli" cargo test --release --locked

install: bundle
	ditto --hfsCompression "$(APP)" "$(DEST)"
	codesign --verify --strict --deep "$(DEST)"

package: export RUSTFLAGS += --remap-path-prefix=$(HOME)=~
package: bundle
	COPYFILE_DISABLE=1 /usr/bin/tar -cJf "$(ARCHIVE)" --uid 0 --gid 0 -C "$$(dirname "$(APP)")" "$$(basename "$(APP)")"
	shasum -a 256 "$(ARCHIVE)"
