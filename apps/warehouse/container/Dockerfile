# ウェアハウスのエンジン（計画06b）。scripts/build-engine.sh が静的リンクしたバイナリを置く。
# 静的リンク（x86_64-unknown-linux-musl）なので、ベースのイメージは要らない。
#
# 計画06c: R2へのS3の要求（opendal の reqwest 0.13）は、OSのルート証明書でTLSを検証する（rustls-platform-verifier）。
# scratch には証明書がないので、Alpineの ca-certificates の束だけを写す（カタログへの要求は webpki-roots を内蔵）。
FROM alpine:3.22 AS certs
RUN apk add --no-cache ca-certificates

FROM scratch
COPY --from=certs /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY shirokuma-server /shirokuma-server
# rustls-native-certs はこの変数を先に見る（場所を明示する）。
ENV SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt
ENV SHIROKUMA_LISTEN=0.0.0.0:8080
EXPOSE 8080
# ウェアハウスDOは起動時に --max-lifetime を渡す。DOを通らずに起動されても、既定で20分で終わる（cost-guard §3.3）。
# ENTRYPOINTは置かない。ctx.container.start({ entrypoint }) はイメージのCMDを置き換える（wrangler devで確認）。
CMD ["/shirokuma-server", "--max-lifetime", "1200"]
