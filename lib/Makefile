CFLAGS=-Wall -g -O2

supervisor:
	cargo build --release --manifest-path $(CURDIR)/../Cargo.toml --bin supervisor
	cp $(CURDIR)/../target/release/supervisor $@

lwip-connect: LDLIBS=-llwipv6
