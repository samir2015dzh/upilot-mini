# Rust 版的镜像（试跑中）。在仓库根目录构建：
#   docker build -f rust/Dockerfile -t upilot-mini:rust .
# 面板页面和默认配置编译进了程序，所以构建时要用到 app/static 和 config。

# 编译一律在本机架构上做，arm64 用交叉编译器：在模拟器里编译要慢十几倍
FROM --platform=$BUILDPLATFORM rust:1.100-slim-trixie AS build
ARG TARGETARCH
WORKDIR /src
RUN set -e; \
    case "$TARGETARCH" in \
      amd64) t=x86_64 deb=x86-64 ;; \
      arm64) t=aarch64 deb=aarch64 ;; \
      *) echo "不支持的架构：$TARGETARCH" >&2; exit 1 ;; \
    esac; \
    target=$t-unknown-linux-gnu; gcc=$t-linux-gnu-gcc; \
    if ! command -v $gcc >/dev/null; then \
      apt-get update; \
      apt-get install -y --no-install-recommends gcc-$deb-linux-gnu libc6-dev-$TARGETARCH-cross; \
      rm -rf /var/lib/apt/lists/*; \
    fi; \
    rustup target add $target; \
    name=$(echo $target | tr a-z- A-Z_); \
    printf 'export CARGO_BUILD_TARGET=%s CARGO_TARGET_%s_LINKER=%s CC_%s=%s\n' \
      $target $name $gcc $(echo $target | tr - _) $gcc > /env
COPY rust/ rust/
COPY app/static/ app/static/
COPY config/config.example.yaml config/config.example.yaml
RUN . /env && cd rust && cargo build --release --locked --bin upilot-mini \
    && mkdir -p /out/doc && cp target/$CARGO_BUILD_TARGET/release/upilot-mini /out/
# 用到的开源库要求随程序附上它们的许可证
RUN . /env && cd rust && cargo tree --locked -e normal --target $CARGO_BUILD_TARGET --prefix none -f '{p}|{l}' \
      | sed 's/ (.*)|/|/; s/ (\*)$//' | grep -v '^upilot-mini' | sort -u > /tmp/list \
    && while IFS='|' read -r name license; do \
         dir=$(ls -d "$CARGO_HOME"/registry/src/*/"$(echo "$name" | sed 's/ v/-/')"); \
         printf '\n======== %s（%s）\n' "$name" "$license"; \
         find "$dir" -maxdepth 1 -type f \( -iname 'licen*' -o -iname 'copying*' -o -iname 'notice*' -o -iname 'copyright*' \) \
           -exec cat {} +; \
       done < /tmp/list > /out/doc/THIRD-PARTY.txt \
    && test "$(grep -c '^======== ' /out/doc/THIRD-PARTY.txt)" = "$(wc -l < /tmp/list)"
COPY LICENSE /out/doc/LICENSE

FROM debian:trixie-slim
ENV TZ=Asia/Shanghai MALLOC_ARENA_MAX=2
COPY --from=build /out/upilot-mini /usr/local/bin/upilot-mini
COPY --from=build /out/doc/ /usr/share/doc/upilot-mini/
# 用户和目录与 Python 版相同，两版的挂载可以互换
RUN useradd -m -u 1000 appuser && mkdir -p /config /media/source && chown -R appuser:appuser /config /media
USER appuser
VOLUME ["/config", "/media"]
EXPOSE 9844
HEALTHCHECK --interval=60s --timeout=10s --start-period=20s --retries=3 CMD ["upilot-mini", "healthcheck"]
ENTRYPOINT ["upilot-mini"]
