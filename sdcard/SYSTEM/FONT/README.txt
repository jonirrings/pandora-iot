FONT16_U.BIN — UTF-8/Unicode 16x16 中文点阵字库
================================================

用途:
  配合固件 `Lcd::show_string(&str)` / 汉字显示实验 (第 7 页) 使用。
  源字符串使用 UTF-8 (&str)，运行时按 Unicode 码点查找 16x16 点阵，
  不再使用 GBK 编码字符串或官方 GBK*.FON 索引方式。
  固件启动或插入 TF 卡时会把本文件同步到 W25Q128 的 0x200000 字库分区
  (1 MB)，之后显示汉字直接从 QSPI Flash 查询，不依赖 TF 卡常驻。

生成来源:
  Noto Sans CJK SC Regular (SIL OFL 1.1) 16px 渲染 + 阈值二值化。
  覆盖 GBK/CP936 可解码的全部非 PUA BMP 字符 (21791 个汉字/符号)。
  生成脚本: scripts/gen_unicode_font.py

文件格式 (小端):
  Header 32 字节:
    0..4   magic       "PFNT"
    4..6   version     u16 = 1
    6      width       u8  = 16
    7      height      u8  = 16
    8..10  glyph_bytes u16 = 32
    10..12 index_entry_bytes u16 = 2
    12..16 glyph_count u32
    16..20 index_offset u32 = 32
    20..24 glyph_offset u32 = 32 + 65536*2 = 131104
    24..28 payload_crc32 u32 (索引表 + 点阵数据的 CRC32)
    28..32 reserved    u32 = 0

  Unicode 平坦索引表 (从 index_offset 开始):
    65536 个 u16 LE 项，覆盖 Unicode BMP 0x0000..0xFFFF。
    值 = glyph_id，0xFFFF 表示该码点无字模。

  字模数据 (从 glyph_offset 开始):
    每个字模 32 字节：16 行 × 2 字节，每行高字节在前，
    bit15 为最左像素，bit0 为最右像素。1 表示点亮(前景)。

示例查询:
  cp = '汉' as u32 (0x6C49)
  glyph_id = u16_le(index_offset + cp*2)
  若 glyph_id != 0xFFFF，则点阵偏移 = glyph_offset + glyph_id*32
  固件内实际读取基址 = 0x200000 (W25Q128 FONT_FLASH_ADDR)
