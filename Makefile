TARGET ?= $(shell uname -m)-unknown-linux-musl
PREFIX ?= $(HOME)/.local
CARGO ?= cargo
CARGO_FLAGS ?= --locked
CARGO_TARGET_DIR ?= target
export CARGO_TARGET_DIR
PYTHON ?= python3

NATIVE_BIN = $(CARGO_TARGET_DIR)/$(if $(CARGO_BUILD_TARGET),$(CARGO_BUILD_TARGET)/)release/pxsh

.PHONY: all test clean install native test-native install-native

all:
	$(CARGO) build --release --target $(TARGET) $(CARGO_FLAGS)
	cp "$(CARGO_TARGET_DIR)/$(TARGET)/release/pxsh" ./pxsh

test: all
	$(CARGO) test --target $(TARGET) $(CARGO_FLAGS)
	$(PYTHON) tests/integration.py ./pxsh

# Leave stripping and link-time optimization to the distribution.
native: export CARGO_PROFILE_RELEASE_STRIP ?= false
native: export CARGO_PROFILE_RELEASE_LTO ?= false
native:
	$(CARGO) build --release $(CARGO_FLAGS)

test-native: native
	$(CARGO) test $(CARGO_FLAGS)
	$(PYTHON) tests/integration.py "$(NATIVE_BIN)"

define install_pxsh
	install -Dm755 "$(1)" "$(DESTDIR)$(PREFIX)/bin/pxsh"
	install -Dm644 man/pxsh.1 "$(DESTDIR)$(PREFIX)/share/man/man1/pxsh.1"
	install -Dm644 LICENSE "$(DESTDIR)$(PREFIX)/share/licenses/pxsh/LICENSE"
endef

install: all
	$(call install_pxsh,./pxsh)

install-native: native
	$(call install_pxsh,$(NATIVE_BIN))

clean:
	$(CARGO) clean
	rm -f pxsh
