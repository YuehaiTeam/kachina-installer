import type { ComponentChildren } from 'preact';
import { useEffect } from 'preact/hooks';

export function Dialog({
  title,
  desc,
  children,
  footer,
  onClose,
  onKeyDown,
}: {
  title: ComponentChildren;
  desc?: ComponentChildren;
  children?: ComponentChildren;
  footer?: ComponentChildren;
  onClose?: () => void;
  onKeyDown?: (e: KeyboardEvent) => void;
}) {
  useEffect(() => {
    if (!onClose) return;
    function onWindowKeyDown(e: KeyboardEvent) {
      if (e.key === 'Escape') {
        e.preventDefault();
        onClose?.();
      }
    }
    window.addEventListener('keydown', onWindowKeyDown);
    return () => window.removeEventListener('keydown', onWindowKeyDown);
  }, [onClose]);

  return (
    <div class="dialog" onKeyDown={onKeyDown} tabIndex={0}>
      <div class="dialog-title">{title}</div>
      {desc ? <div class="dialog-desc">{desc}</div> : null}
      <div class="dialog-body">{children}</div>
      {footer ? <div class="dialog-footer">{footer}</div> : null}
    </div>
  );
}
