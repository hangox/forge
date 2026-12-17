// manager/drizzle.config.ts —— drizzle-kit generate 用，产出的迁移 SQL 落 drizzle/，进仓库。
import { defineConfig } from 'drizzle-kit'

export default defineConfig({
  dialect: 'sqlite',
  schema: './src/db/schema.ts',
  out: './drizzle',
})
