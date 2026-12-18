APP = target/Raster.app
DEST = $(HOME)/Applications/Raster.app

.PHONY: bundle install
bundle:
	cargo build --locked --release
	mkdir -p "$(APP)/Contents/MacOS" "$(APP)/Contents/Resources"
	cp Info.plist "$(APP)/Contents/"
	cp Raster.icns "$(APP)/Contents/Resources/"
	cp target/release/raster "$(APP)/Contents/MacOS/Raster"
	codesign --force --sign - "$(APP)"
	codesign --verify --strict "$(APP)"

install: bundle
	ditto "$(APP)" "$(DEST)"
	codesign --verify --strict "$(DEST)"
