# Micro kernel

The guest will use a custom kernel because Alpine's `linux-lts` and
`linux-virt` make VIRTIO_BLK and EXT4_FS modular and do not provide
VIRTIO_VSOCK, so they cannot boot the moduleless agent-as-PID-1 image with its
vsock transport. The CI kernel builds virtio block, PCI, console, vsock, ext4,
initrd, devtmpfs, and the cgroup and pids controllers in, with the network
stack compiled in and other settings left at architecture defconfig defaults.
The hypervisor attaches no
NIC, so the guest has no network path. The arm64 Image from `micro-kernel` CI
run 49028589173 (arm64 job) was live-booted on macOS arm64 with
Virtualization.framework on 2026-12-13. Image SHA-256:
`1565c54ac299a927f74e6cd60bdc0408cce36c5b346a5de7545aff092171fb07`.
Source `linux-7.3.8.tar.xz` SHA-256:
`92e118f37ec9971bb20f91144cc5907fac4af7899f60109681ce2462e0e22eec`.
Config SHA-256 from `SHA256SUMS`:
`9410e7391db773d2b0ce240aea6a21e7e2c79242eb8c83fa59a9cbc7a8d6b7f1`;
`.config` is included in the uploaded artifact. This records the arm64 boot
only; x86_64 was not verified live.
