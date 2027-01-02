PREFIX ?= /usr/local
BINDIR ?= $(PREFIX)/bin
LIBEXECDIR ?= $(PREFIX)/libexec/helix
DATADIR ?= $(PREFIX)/share/helix
RUNTIME_DIR ?= $(DATADIR)/runtime
CARGO ?= cargo

ifeq ($(shell id -u),0)
SUDO ?=
else
SUDO ?= sudo
endif

.PHONY: build-linux install-linux

build-linux:
	$(CARGO) build --release --locked

install-linux: build-linux
	@mkdir -p target
	@printf '%s\n' '#!/bin/sh' 'HELIX_RUNTIME="$${HELIX_RUNTIME:-$(RUNTIME_DIR)}" exec "$(LIBEXECDIR)/hx" "$$@"' > target/hx-wrapper
	$(SUDO) install -d "$(DESTDIR)$(BINDIR)" "$(DESTDIR)$(LIBEXECDIR)" "$(DESTDIR)$(DATADIR)"
	$(SUDO) install -m 755 target/release/hx "$(DESTDIR)$(LIBEXECDIR)/hx"
	$(SUDO) install -m 755 target/hx-wrapper "$(DESTDIR)$(BINDIR)/hx"
	$(SUDO) rm -rf "$(DESTDIR)$(RUNTIME_DIR)"
	$(SUDO) cp -R runtime "$(DESTDIR)$(RUNTIME_DIR)"
	@echo "Installed hx to $(DESTDIR)$(BINDIR)/hx"
	@echo "Runtime installed to $(DESTDIR)$(RUNTIME_DIR)"
