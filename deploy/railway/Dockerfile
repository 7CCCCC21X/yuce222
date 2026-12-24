# 只跑三组模拟的容器，给 Railway 用：方案第 10 页建议在新加坡跑一份，和东京比延迟。
# 不会挂真实订单：start.sh 写死了模拟运行。真正挂单的机器人装在自己的服务器上，见 docs/部署说明.md。
FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked --bin predict-preopen

FROM debian:bookworm-slim
COPY --from=build /src/target/release/predict-preopen /usr/local/bin/predict-preopen
COPY deploy/railway/start.sh /usr/local/bin/start
RUN chmod 755 /usr/local/bin/start && predict-preopen version
CMD ["start"]
