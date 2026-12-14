TARGET ?= $(shell uname -m)-unknown-linux-musl
PREFIX ?= $(HOME)/.local
CARGO ?= cargo
.PHONY: all test clean install
all:
	$(CARGO) build --release --target $(TARGET) --locked
	cp target/$(TARGET)/release/pxsh ./pxsh
test: all
	$(CARGO) test --target $(TARGET) --locked
	python3 tests/integration.py ./pxsh
install: all
	install -Dm755 pxsh "$(DESTDIR)$(PREFIX)/bin/pxsh"
clean:
	$(CARGO) clean
	rm -f pxsh
