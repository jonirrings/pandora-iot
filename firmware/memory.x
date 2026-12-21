MEMORY
{
  FLASH (rx) : ORIGIN = 0x08010000, LENGTH = 446K
  RAM (rwx) : ORIGIN = 0x20000000, LENGTH = 96K
  RAM2 (rwx) : ORIGIN = 0x10000000, LENGTH = 32K
}

SECTIONS
{
  /* 长期规范: 所有 #[link_section = ".ram2"] 的静态缓冲由链接器统一分配到 RAM2；
     NOLOAD 段由固件启动早期 ram2::clear_all() 清零 (不占用 Flash) */
  .ram2 (NOLOAD) : ALIGN(8)
  {
    __sram2 = .;
    KEEP(*(.ram2 .ram2.*));
    . = ALIGN(8);
    __eram2 = .;
  } > RAM2
} INSERT AFTER .uninit;

ASSERT(__sram2 >= ORIGIN(RAM2), "RAM2 start out of range")
ASSERT(__eram2 <= ORIGIN(RAM2) + LENGTH(RAM2), "RAM2 section overflow")
ASSERT(__eram2 >= __sram2, "RAM2 section invalid")
