APP = target/Raster.app
DEST = $(HOME)/Applications/Raster.app
VERSION := $(shell plutil -extract CFBundleShortVersionString raw -o - Info.plist)
ARCHIVE = target/Raster-$(VERSION)-$(shell lipo -archs "$(APP)/Contents/MacOS/Raster").zip

.PHONY: bundle install package
bundle:
	cargo build --locked --release
	mkdir -p "$(APP)/Contents/MacOS" "$(APP)/Contents/Resources"
	cp Info.plist "$(APP)/Contents/"
	cp Raster.icns "$(APP)/Contents/Resources/"
	install -m 0644 target/swift/checkouts/SwiftTerm/LICENSE "$(APP)/Contents/Resources/SwiftTerm-LICENSE.txt"
	cp target/release/raster "$(APP)/Contents/MacOS/Raster"
	codesign --force --sign - "$(APP)"
	codesign --verify --strict "$(APP)"

install: bundle
	ditto "$(APP)" "$(DEST)"
	codesign --verify --strict "$(DEST)"

package: export RUSTFLAGS += --remap-path-prefix=$(HOME)=~
package: bundle
	ditto -c -k --keepParent --norsrc "$(APP)" "$(ARCHIVE)"
	shasum -a 256 "$(ARCHIVE)"
