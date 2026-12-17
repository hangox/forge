#!/usr/bin/env node
// forge-runner 入站面脚手架的最小烟囱测试：证明"client→runner 走 data 网络"
// 这条路径打得通。这是 `fake-client-lib.mjs` 现在唯一能真正跑通的部分——
// 同步端点和 device_token 鉴权都还没实现，见那份文件头的说明。
//
// 这个脚本本身必须跑在一个接入了 `${COMPOSE_PROJECT_NAME}_data` 网络的容器
// 里（不是宿主机——runner 的 7979 没有映射到宿主机，见 fake-client-lib.mjs
// 里"接入形态"那节的理由）。用法：
//
//   RUN_ID=t_xxx
//   docker run --rm \
//     --network "forge-${RUN_ID}_data" \
//     -v "$(pwd)/tests/integration/scenarios:/scenarios:ro" \
//     -w /scenarios \
//     node:22-slim node fake-client-smoke.mjs

import { req } from './fake-client-lib.mjs'

const RUNNER_DATA_URL = process.env.RUNNER_DATA_URL ?? 'http://runner-data:7979'

const res = await req(RUNNER_DATA_URL, 'GET', '/healthz')
const body = await res.json()
console.log('status:', res.status)
console.log('body:', JSON.stringify(body, null, 2))

if (res.status !== 200) {
  console.error('❌ 打不通 runner 的 7979（data 网络）')
  process.exit(1)
}
console.log('✅ client(data 网络) → runner:7979 的路径打通，脚手架的网络接入形态验证通过')
