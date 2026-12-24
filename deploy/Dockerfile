# Packs the finished Linux program (renamed to `aurora`, next to this file)
# and the Windows worker of the same commit (`aurora-worker.exe`), which the
# server offers for download, into an image; nothing is compiled here. See
# docs/nas.md.
FROM alpine:3.21

RUN adduser -D -H -u 99 -G users -s /sbin/nologin aurora \
    && mkdir -p /data /backups \
    && chown aurora:users /data /backups

COPY aurora /usr/local/bin/aurora
COPY aurora-worker.exe /usr/local/bin/aurora-worker.exe
RUN chmod 0755 /usr/local/bin/aurora && chmod 0644 /usr/local/bin/aurora-worker.exe

USER aurora:users
WORKDIR /data
VOLUME /data
EXPOSE 8787

HEALTHCHECK --interval=30s --timeout=5s --start-period=60s --retries=3 \
    CMD wget -q -O /dev/null http://127.0.0.1:8787/health || exit 1

ENTRYPOINT ["aurora"]
CMD ["--db", "/data/aurora.db", "--host", "0.0.0.0", "--port", "8787"]
