# 空のContainer: busyboxのHTTPサーバーで固定の文字列を返すだけ
FROM busybox:1.37
RUN mkdir -p /www && echo "container-smoke ok" > /www/index.html
EXPOSE 8080
CMD ["httpd", "-f", "-p", "8080", "-h", "/www"]
