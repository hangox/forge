# D 档 T23（13-06 §5.8）：proxy.tcp 场景的 target——一个只在 target_net 的 HTTP echo。
# 返回可识别的「hello from proxy target」正文，供构建容器经 proxy.tcp 访问后断言。
# runner 不挂 target_net，所以 runner 及其构建容器无法直连这里，只能走 proxy.tcp → client。
FROM alpine:3.20
RUN apk add --no-cache python3
COPY server.py /server.py
EXPOSE 8080
CMD ["python3", "/server.py"]
