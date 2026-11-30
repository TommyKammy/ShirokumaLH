# ウェアハウスのエンジン（計画06b）。scripts/build-engine.sh が静的リンクしたバイナリを置く。
# 静的リンク（x86_64-unknown-linux-musl）なので、ベースのイメージは要らない。
FROM scratch
COPY shirokuma-server /shirokuma-server
ENV SHIROKUMA_LISTEN=0.0.0.0:8080
EXPOSE 8080
# ウェアハウスDOは起動時に --max-lifetime を渡す。DOを通らずに起動されても、既定で20分で終わる（cost-guard §3.3）。
# ENTRYPOINTは置かない。ctx.container.start({ entrypoint }) はイメージのCMDを置き換える（wrangler devで確認）。
CMD ["/shirokuma-server", "--max-lifetime", "1200"]
