import { useEffect, useRef, useState } from 'preact/hooks';
import { t } from '../i18n';
import { invoke } from '../host';
import { errorDialogArgs, intent, isCdkInvalid, type UiState } from '../state';
import { Dialog } from '../ui/Dialog';
import { Input } from '../ui/Input';
import { Spinner } from '../ui/Spinner';

export function CdkPanel({
  ui,
  verifyUri,
  onCancel,
  onConfirmed,
}: {
  ui: UiState;
  verifyUri?: string | null;
  onCancel: () => void;
  onConfirmed: () => void;
}) {
  const [value, setValue] = useState(ui.options.mirrorc_cdk ?? '');
  const checking = ui.cdk.kind === 'checking';
  const uri = verifyUri || ui.options.source_uri;

  useEffect(() => {
    if (isCdkInvalid(ui.cdk)) {
      void invoke('error_dialog', errorDialogArgs(ui.cdk));
    }
  }, [ui.cdk]);

  const prevKind = useRef(ui.cdk.kind);
  useEffect(() => {
    if (prevKind.current === 'checking' && ui.cdk.kind === 'ok') {
      onConfirmed();
    }
    prevKind.current = ui.cdk.kind;
  }, [ui.cdk, onConfirmed]);

  function submit() {
    if (checking) return;
    void intent({ kind: 'set_cdk', cdk: value, uri });
    if (!value) {
      onConfirmed();
    }
  }

  return (
    <Dialog
      title={<div class="title">{t('dialog.mirrorc_cdk_title')}</div>}
      desc={<div class="desc">{t('dialog.mirrorc_cdk_hint')}</div>}
      onClose={onCancel}
      footer={
        <>
          <button class="btn btn-install neutral" onClick={onCancel}>
            {t('dialog.cancel')}
          </button>
          <button class="btn btn-install" disabled={checking} onClick={submit}>
            {checking ? <Spinner size={16} /> : null}
            {t('dialog.ok')}
          </button>
        </>
      }
    >
      <Input
        class="cdk-input"
        value={value}
        placeholder={t('dialog.mirrorc_cdk_placeholder')}
        onInput={setValue}
        onKeyDown={(e) => {
          if (e.key === 'Enter' && !e.isComposing && !checking) {
            e.preventDefault();
            submit();
          }
        }}
      />
      <div class="cdk-link">
        <a
          onClick={() =>
            void invoke('launch', {
              path: `https://mirrorchyan.com/?source=${encodeURIComponent(`Kachina${ui.project.app_name}`)}`,
            })
          }
        >
          {t('dialog.mirrorc_cdk_get')}
        </a>
      </div>
    </Dialog>
  );
}
