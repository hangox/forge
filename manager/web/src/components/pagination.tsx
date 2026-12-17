// manager/web/src/components/pagination.tsx
//
// Jobs 列表用的简单分页条（05 篇「← 上一页  1/3  下一页 →」），服务端分页。

import { Button } from '@/components/ui/button'

export function Pagination({
  page,
  totalPages,
  onChange,
}: {
  page: number
  totalPages: number
  onChange: (page: number) => void
}) {
  if (totalPages <= 1) return null

  return (
    <div className="flex items-center justify-center gap-4 border-t border-zinc-200 px-5 py-3 text-sm text-zinc-600">
      <Button variant="outline" size="sm" disabled={page <= 1} onClick={() => onChange(page - 1)}>
        ← 上一页
      </Button>
      <span className="font-mono text-xs text-zinc-500">
        {page} / {totalPages}
      </span>
      <Button variant="outline" size="sm" disabled={page >= totalPages} onClick={() => onChange(page + 1)}>
        下一页 →
      </Button>
    </div>
  )
}
