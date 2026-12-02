/**
 * Empty state: no session is open yet. It carries the same brand mark the hero
 * uses, one line saying what to do, and the start action the sidebar offers —
 * a session is created in a working directory the reader types (the discovered
 * projects are candidates), so this state can start even when nothing has been
 * discovered yet.
 */

import { Button, IconPlusOutlineMedium } from '../ui/primitives/index.ts'
import { MinkMark } from './brand/MinkMark.tsx'
import type { ProjectGroup } from './sidebar/SessionBrowser.tsx'
import css from './EmptyState.module.css'

/**
 * Render the empty state.
 * @param props.project - the project a new session would go into, when one is known.
 * @param props.notice - load failure or command notice to report.
 * @param props.onCreate - open the new-task dialog, seeded from that project.
 * @returns the state element tree.
 */
export function EmptyState({ project, loading = false, notice, onCreate }: {
  project: ProjectGroup | undefined
  /** The catalog has not answered yet: the note and the action would both change
   *  wording (and width) the moment it does, which reads as a flash on startup. */
  loading?: boolean
  notice: string | undefined
  onCreate: (project: ProjectGroup | undefined) => void
}) {
  // 整块占位、一次显形：`visibility` 仍参与布局，所以尺寸自首帧起就是最终值，
  // 品牌标/标题不会因为下面的文案变化而移动；内容等目录回来再一起出现。
  const pending = loading ? { visibility: 'hidden' as const } : undefined
  return (
    <div className={css.root} data-empty-state>
      <div className={css.stack} style={pending}>
        <span className={css.mark}><MinkMark size={38} /></span>
        <h1 className={css.title}>今天想让 Mink 做什么？</h1>
        {/* 目录还没回来时这两行**占位但不可见**：它们会从"没有项目 / 新建项目"
            变成"从左侧选择 <项目> …/在 <项目> 新建任务"，文案和按钮宽度一起跳，
            首屏看起来就是闪一下。用 `visibility` 而不是不渲染——`.stack` 是居中
            列，元素少了整块会重新居中，品牌标就会往下掉。 */}
        <p className={css.note}>
          {project === undefined
            ? '还没有发现任何项目：先打开一个工作目录，再发送首条消息。'
            : `从左侧选择 ${project.name} 里的会话，或在这里新建一个。`}
        </p>
        <Button
          variant="primary"
          className={css.start}
          onClick={() => { onCreate(project) }}
        >
          <IconPlusOutlineMedium size={14} />
          {project === undefined ? '新建项目' : `在 ${project.name} 新建任务`}
        </Button>
        {notice !== undefined && <p className={css.notice} role="status">{notice}</p>}
      </div>
    </div>
  )
}
