-- 「同一个文件换了路径」（改名 / 移动 / 硬链接）复用已算好的 SHA1：按 设备:inode 找。
CREATE INDEX IF NOT EXISTS idx_ino ON files(ino);
