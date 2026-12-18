APP = target/Raster.app
CLI = $(HOME)/.local/bin/raster
DEST = $(HOME)/Applications/Raster.app
VERSION := $(shell plutil -extract CFBundleShortVersionString raw -o - Info.plist)
ARCHIVE = target/Raster-$(VERSION)-$(shell lipo -archs "$(APP)/Contents/MacOS/Raster").zip

.PHONY: bundle cli install package
bundle:
	cargo build --locked --release
	mkdir -p "$(APP)/Contents/MacOS" "$(APP)/Contents/Resources"
	cp Info.plist "$(APP)/Contents/"
	cp Raster.icns "$(APP)/Contents/Resources/"
	install -m 0644 target/swift/checkouts/SwiftTerm/LICENSE "$(APP)/Contents/Resources/SwiftTerm-LICENSE.txt"
	cp target/release/raster "$(APP)/Contents/MacOS/Raster"
	codesign --force --sign - "$(APP)"
	codesign --verify --strict "$(APP)"

cli: bundle
	mkdir -p "$(HOME)/.local/bin"
	@test "$$(readlink "$(CLI)")" = "$(CURDIR)/$(APP)/Contents/MacOS/Raster" || ln -s "$(CURDIR)/$(APP)/Contents/MacOS/Raster" "$(CLI)"

install: bundle
	ditto "$(APP)" "$(DEST)"
	codesign --verify --strict "$(DEST)"

package: export RUSTFLAGS += --remap-path-prefix=$(HOME)=~
package: bundle
	ditto -c -k --keepParent --norsrc "$(APP)" "$(ARCHIVE)"
	shasum -a 256 "$(ARCHIVE)"
