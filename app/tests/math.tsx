// Browser fixture for KaTeX math rendering and CJK bold punctuation in ChatMarkdown and MdPreview.
import { useState } from 'react';
import { createRoot } from 'react-dom/client';
import '@fontsource-variable/inter';
import '../src/back';
import { ChatMarkdown } from '../src/components/ChatMarkdown';
import { MdPreview } from '../src/components/FilePreview';
import { Overlays } from '../src/components/Overlay';
import { setLangPref } from '../src/i18n';
import { setTheme } from '../src/theme';
import '../src/styles.css';

function Fixture() {
  const [message, setMessage] = useState({ text: '', streaming: false });
  const [previewText, setPreviewText] = useState('');
  const [showPreview, setShowPreview] = useState(false);

  Object.assign(window, {
    setMessage,
    setPreviewText,
    setShowPreview,
    setTheme,
    setLangPref,
  });

  return (
    <div className="app" style={{ height: 'auto', minHeight: '100vh', padding: 16 }}>
      <main className="main" style={{ width: '100%', maxWidth: 840, margin: '0 auto', borderRadius: 12, overflow: 'hidden' }}>
        <div className="chat modern" style={{ overflowY: 'visible', overflowX: 'hidden' }}>
          <div className="chat-inner">
            <div className="msg-assistant">
              <ChatMarkdown {...message} />
            </div>
          </div>
        </div>
        {showPreview && (
          <div style={{ borderTop: '1px solid var(--border)', marginTop: 12 }}>
            <MdPreview hostId="local" path="D:/docs/math.md" text={previewText} onOpen={() => {}} />
          </div>
        )}
      </main>
      <Overlays />
    </div>
  );
}

setLangPref('zh');
createRoot(document.getElementById('root')!).render(<Fixture />);
