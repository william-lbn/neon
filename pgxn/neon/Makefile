# pgxs/neon/Makefile


MODULE_big = neon
OBJS = \
	$(WIN32RES) \
	communicator.o \
	communicator_process.o \
	dsg_control.o \
	extension_server.o \
	file_cache.o \
	hll.o \
	libpagestore.o \
	logical_buffer_demand.o \
	logical_replication_monitor.o \
	neon.o \
	neon_lwlsncache.o \
	neon_pgversioncompat.o \
	neon_perf_counters.o \
	neon_utils.o \
	neon_walreader.o \
	pagestore_smgr.o \
	relsize_cache.o \
	slru_download.o \
	unstable_extensions.o \
	walproposer.o \
	walproposer_pg.o \
	neon_ddl_handler.o \
	walsender_hooks.o \
	$(NEON_CARGO_ARTIFACT_TARGET_DIR)/libcommunicator.a

PG_CPPFLAGS = -I$(libpq_srcdir)
SHLIB_LINK_INTERNAL = $(libpq)
SHLIB_LINK = -lcurl

UNAME_S := $(shell uname -s)
ifeq ($(UNAME_S), Darwin)
    SHLIB_LINK += -framework Security -framework CoreFoundation -framework SystemConfiguration

    # Link against object files for the current macOS version, to avoid spurious linker warnings.
    MACOSX_DEPLOYMENT_TARGET := $(shell xcrun --sdk macosx --show-sdk-version)
    export MACOSX_DEPLOYMENT_TARGET
else ifeq ($(UNAME_S), Linux)
    SHLIB_LINK += -Wl,-z,noexecstack
endif

EXTENSION = neon
DATA = \
	neon--1.0.sql \
	neon--1.0--1.1.sql \
	neon--1.1--1.2.sql \
	neon--1.2--1.3.sql \
	neon--1.3--1.4.sql \
	neon--1.4--1.5.sql \
	neon--1.5--1.6.sql \
	neon--1.6--1.7.sql \
	neon--1.7--1.6.sql \
	neon--1.7--1.8.sql \
	neon--1.8--1.7.sql \
	neon--1.8--1.9.sql \
	neon--1.9--1.8.sql \
	neon--1.9--1.10.sql \
	neon--1.10--1.9.sql \
	neon--1.10--1.11.sql \
	neon--1.11--1.10.sql \
	neon--1.11--1.12.sql \
	neon--1.12--1.11.sql \
	neon--1.12--1.13.sql \
	neon--1.13--1.12.sql \
	neon--1.13--1.14.sql \
	neon--1.14--1.13.sql \
	neon--1.14--1.15.sql \
	neon--1.15--1.14.sql \
	neon--1.15--1.16.sql \
	neon--1.16--1.15.sql \
	neon--1.16--1.17.sql \
	neon--1.17--1.18.sql \
	neon--1.18--1.17.sql \
	neon--1.18--1.19.sql \
	neon--1.19--1.18.sql \
	neon--1.20--1.21.sql \
	neon--1.21--1.20.sql \
	neon--1.19--1.20.sql \
	neon--1.20--1.19.sql \
	neon--1.17--1.16.sql \
	neon--1.6--1.5.sql \
	neon--1.5--1.4.sql \
	neon--1.4--1.3.sql \
	neon--1.3--1.2.sql \
	neon--1.2--1.1.sql \
	neon--1.1--1.0.sql
PGFILEDESC = "neon - cloud storage for PostgreSQL"

EXTRA_CLEAN = \
	libwalproposer.a

WALPROP_OBJS = \
	$(WIN32RES) \
	walproposer.o \
	neon_utils.o \
	walproposer_compat.o

# libcommunicator.a is built by cargo from the Rust sources under communicator/
# subdirectory. `cargo build` also generates communicator_bindings.h.
communicator_process.o: communicator/communicator_bindings.h
file_cache.o: communicator/communicator_bindings.h

$(NEON_CARGO_ARTIFACT_TARGET_DIR)/libcommunicator.a communicator/communicator_bindings.h &:
	(cd $(srcdir)/communicator && cargo build $(CARGO_BUILD_FLAGS) $(CARGO_PROFILE))
	test -s $(srcdir)/communicator/communicator_bindings.h

# Force `cargo build` every time. Some of the Rust sources might have
# changed.
.PHONY: $(NEON_CARGO_ARTIFACT_TARGET_DIR)/libcommunicator.a communicator/communicator_bindings.h

.PHONY: walproposer-lib
walproposer-lib: CPPFLAGS += -DWALPROPOSER_LIB
walproposer-lib: libwalproposer.a;

.PHONY: libwalproposer.a
libwalproposer.a: $(WALPROP_OBJS)
	$(RM) $@
	$(AR) $(AROPT) $@ $^

# needs vars:
# FIND_TYPEDEF pointing to find_typedef
# INDENT pointing to pg_bsd_indent
# PGINDENT_SCRIPT pointing to pgindent (be careful with PGINDENT var name:
#   pgindent will pick it up as pg_bsd_indent path).
.PHONY: pgindent
pgindent:
	+@ echo top_srcdir=$(top_srcdir) top_builddir=$(top_builddir) srcdir=$(srcdir)
	$(FIND_TYPEDEF) . > neon.typedefs
	INDENT=$(INDENT) $(PGINDENT_SCRIPT) --typedefs neon.typedefs $(srcdir)/*.c $(srcdir)/*.h

PG_CONFIG = pg_config
PGXS := $(shell $(PG_CONFIG) --pgxs)
include $(PGXS)

# Release builds may omit generated dependencies. Recompile both forms.
walproposer.o walproposer.bc: $(srcdir)/walproposer_sync.h

# Explicit native check. Use the same PGXS, headers and flags as this build.
.PHONY: check-walproposer-sync
check-walproposer-sync:
	@set -eu; \
	dir=$$(mktemp -d ./walproposer-check.XXXXXXXX); \
	trap 'rm -f "$$dir/check"; rmdir "$$dir"' EXIT; \
	$(CC) $(CPPFLAGS) $(CFLAGS) -I$(srcdir) \
		$(srcdir)/tests/walproposer_sync.c -o "$$dir/check"; \
	"$$dir/check"
