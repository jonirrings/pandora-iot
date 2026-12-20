use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let manifest_dir = env::var("CARGO_MANIFEST_DIR").unwrap();
    // 链接器需要找到 memory.x (cortex-m-rt 的 link.x 通过 INCLUDE memory.x 引用)
    println!("cargo:rustc-link-arg=-L{}", manifest_dir);
    println!("cargo:rerun-if-changed=memory.x");

    // 编译 WICED 所需的 C 可变参数 shim (rt_snprintf/rt_kprintf/printf/puts)
    println!("cargo:rerun-if-changed=csrc/wiced_shims.c");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let shim_obj = out_dir.join("wiced_shims.o");
    let status = Command::new("arm-none-eabi-gcc")
        .args([
            "-mcpu=cortex-m4",
            "-mthumb",
            "-mfpu=fpv4-sp-d16",
            "-mfloat-abi=hard",
            "-O2",
            "-ffunction-sections",
            "-fdata-sections",
            "-fno-common",
            "-c",
        ])
        .arg("csrc/wiced_shims.c")
        .arg("-o")
        .arg(&shim_obj)
        .status()
        .expect("failed to run arm-none-eabi-gcc (请确认已安装 arm-none-eabi-gcc)");
    assert!(status.success(), "compiling csrc/wiced_shims.c failed");

    // 链接和 Rust 固件 ABI 一致的 WICED 静态库 (闭源预编译)
    let wifi_lib = PathBuf::from(&manifest_dir).join("vendor/libwifi_6181_0.2.5_armcm4_gcc.a");
    println!("cargo:rerun-if-changed={}", wifi_lib.display());
    println!("cargo:rustc-link-arg=--start-group");
    println!("cargo:rustc-link-arg={}", shim_obj.display());
    println!("cargo:rustc-link-arg={}", wifi_lib.display());
    println!("cargo:rustc-link-arg=--end-group");
}
