CXX ?= g++
CXXFLAGS ?= -O2 -std=c++17 -Wall -Wextra -Wpedantic
LDFLAGS ?= -static -s
PREFIX ?= $(HOME)/.local
HEADERS = $(wildcard *.hpp)
.PHONY: all test clean install
all: pxsh
pxsh: main.cpp $(HEADERS)
	$(CXX) $(CXXFLAGS) -o $@ $< $(LDFLAGS) -lutil
tests/%.test: tests/%.cpp $(HEADERS)
	$(CXX) $(CXXFLAGS) -o $@ $< $(LDFLAGS)
test: pxsh tests/remote.test tests/hosts.test
	./tests/hosts.test
	./tests/remote.test
	python3 tests/integration.py
install: pxsh
	install -Dm755 pxsh "$(DESTDIR)$(PREFIX)/bin/pxsh"
clean:
	rm -f pxsh tests/*.test
